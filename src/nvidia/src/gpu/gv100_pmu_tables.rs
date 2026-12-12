//! #136 (opt-in, `v100_pmu_power=1`): the nine PMU board-object groups the stock 580.178.04 RM sends
//! (PERF: VFE vars/equations, vpstates, pstates; PMGR: I2C devices, power equations,
//! sensors, devices, policies) before its PWR_DEVICE copy-out, built from the VBIOS.
//!
//! Evidence: [O] — every mapping was matched against one adapter-board V100-SXM2-16GB's
//! stock super-surface (read back through BAR2 after a stock 580.178.04 init, in a VFIO
//! VM) and its VBIOS, not REA-confirmed against `nv-kernel.o_binary`. On that card all nine
//! groups are byte-identical to stock; several fields are [O] constants (marked).
//! [A]: the 0x27 header word 108000 is clock domain 0x17 in `_nv020519rm`.
//!
//! Also the twelve requests that send them (nine `BOARDOBJ_GRP_CMD` SETs, then the
//! PWR_DEVICE status copy-out stock sends to read power) and the copy-out's surface
//! region, so no recorded stock bytes are needed: see [`request_len`], [`request_byte`],
//! [`copy_out_byte`].
//!
//! Every VBIOS read is bounds-checked: a table this code does not understand yields
//! `None`, never a panic.
use crate::gpu::{pmu_pmgr, pmu_volt, rom_dcb};
use crate::le;
use nv_rs_abi::NvStatus;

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

/// A VBIOS image with its BIT 'P' (v2) data located.
#[derive(Clone, Copy)]
pub struct Vbios<'a> {
    rom: &'a [u8],
    p: usize,
    /// The 'P' token's declared data size: slots at or past it are absent.
    p_len: usize,
    /// Pointers above `base` (the legacy image length) live in the extended image: add
    /// `expansion` (`gr_level::vbios_expansion`; strict `>` as in `gr_level::vbios_overrides`).
    base: u32,
    expansion: u32,
}

impl<'a> Vbios<'a> {
    /// `bit`: offset of the BIT header (`rom_bit::locate`).
    pub fn new(rom: &'a [u8], bit: u32, base: u32, expansion: u32) -> Option<Self> {
        let bit = bit as usize;
        let header_size = usize::from(*rom.get(bit + 8)?);
        let token_size = usize::from(*rom.get(bit + 9)?);
        let tokens = usize::from(*rom.get(bit + 10)?);
        if !(6..8).contains(&token_size) {
            return None;
        }
        let mut i = 0;
        while i < tokens {
            let t = bit + header_size + token_size * i;
            if *rom.get(t)? == 0x50 && *rom.get(t + 1)? == 2 {
                // BIT token: id, version, data size (u16), data pointer (u16).
                let size = usize::from(u16::from_le_bytes([*rom.get(t + 2)?, *rom.get(t + 3)?]));
                let data = usize::from(u16::from_le_bytes([*rom.get(t + 4)?, *rom.get(t + 5)?]));
                return Some(Self {
                    rom,
                    p: data,
                    p_len: size,
                    base,
                    expansion,
                });
            }
            i += 1;
        }
        None
    }

    fn b(&self, at: usize) -> Option<u8> {
        self.rom.get(at).copied()
    }
    fn u16(&self, at: usize) -> Option<u16> {
        Some(u16::from_le_bytes([self.b(at)?, self.b(at + 1)?]))
    }
    fn u32(&self, at: usize) -> Option<u32> {
        Some(u32::from_le_bytes([
            self.b(at)?,
            self.b(at + 1)?,
            self.b(at + 2)?,
            self.b(at + 3)?,
        ]))
    }
    fn remap(&self, pointer: u32) -> Option<usize> {
        let p = if pointer <= self.base {
            pointer
        } else {
            pointer.checked_add(self.expansion)?
        };
        let p = p as usize;
        (p < self.rom.len()).then_some(p)
    }
    /// BIT 'P' table pointer at `slot` (byte offset into the 'P' data). A slot outside
    /// the token's declared data size is absent, not read from whatever follows it.
    fn table(&self, slot: usize) -> Option<usize> {
        if slot.checked_add(4)? > self.p_len {
            return None;
        }
        self.remap(self.u32(self.p + slot)?)
    }
    /// Same as [`Self::table`], treating a raw `0` pointer as absent rather than ROM byte 0.
    fn table_nonzero(&self, slot: usize) -> Option<usize> {
        if slot.checked_add(4)? > self.p_len {
            return None;
        }
        let ptr = self.u32(self.p + slot)?;
        if ptr == 0 {
            return None;
        }
        self.remap(ptr)
    }
    /// Returns `true` iff the full declared table extent `t + hs + n * es` fits inside `self.rom`.
    fn table_fits(&self, t: usize, hs: usize, es: usize, n: usize) -> bool {
        crate::gpu::rom_bit::table_extent_fits(self.rom.len(), t, hs, es, n)
    }
    /// BIT 'P' table pointer at `slot`:
    /// - `Ok(None)` when `slot >= self.p_len` (absent in a valid shorter BIT 'P' token) or when
    ///   a complete 4-byte pointer is explicitly zero (`FanCoolerTablePtr == 0` on passive V100);
    /// - `Ok(Some(off))` when a non-zero pointer maps inside `self.rom`;
    /// - `Err(())` when `slot` starts inside `self.p_len` but extends past `self.p_len` (truncated
    ///   pointer), when `self.rom` is truncated, or when a non-zero pointer maps past ROM end.
    fn table_ptr_status(&self, slot: usize) -> Result<Option<usize>, ()> {
        if slot >= self.p_len {
            return Ok(None);
        }
        if slot.checked_add(4).is_none_or(|end| end > self.p_len) {
            return Err(());
        }
        let Some(ptr) = self.u32(self.p + slot) else {
            return Err(());
        };
        if ptr == 0 {
            return Ok(None);
        }
        self.remap(ptr).map(Some).ok_or(())
    }
    fn dcb_i2c_devices(&self) -> Option<usize> {
        let dcb = usize::from(self.u16(0x36)?);
        Some(usize::from(self.u16(dcb + 0x12)?))
    }
    /// Looks up a GPIO entry by ROM function ID in the DCB 4.0/4.1 GPIO assignment table
    /// (`dcb + 0x0a`, verified against `_nv059910rm` / `rom_dcb::DcbGpioEntry`).
    /// Returns `(entry, table_version)` (`0x40` or `0x41`) only when the full DCB GPIO table
    /// parses cleanly and the matched physical pin is within GV100's 32-pin limit
    /// ([`pmu_pmgr::GV100_GPIO_PIN_COUNT`]); DCB 4.1 `skipEntry` (`w0 & 0x40`) decodes as
    /// `pin == 0xff` and is skipped here to match `_nv059910rm:2b6e40`.
    fn dcb_gpio_lookup(&self, func_id: u8) -> Option<(crate::gpu::rom_dcb::DcbGpioEntry, u8)> {
        if func_id == 0xff {
            return None;
        }
        let mut found = None;
        for_each_dcb_gpio(self, |entry, ver| {
            if found.is_none()
                && entry.function == func_id
                && entry.pin < pmu_pmgr::GV100_GPIO_PIN_COUNT
            {
                found = Some((entry, ver));
            }
        })?;
        found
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
        let b = v.to_le_bytes();
        self.u8(at, b[0])?;
        self.u8(at + 1, b[1])
    }
    fn u32(&mut self, at: usize, v: u32) -> Option<()> {
        let b = v.to_le_bytes();
        let mut i = 0;
        while i < 4 {
            self.u8(at + i, b[i])?;
            i += 1;
        }
        Some(())
    }
    fn u64(&mut self, at: usize, v: u64) -> Option<()> {
        self.u32(at, v as u32)?;
        self.u32(at + 4, (v >> 32) as u32)
    }
    /// Copy `n` VBIOS bytes from `from` to `at`.
    fn copy(&mut self, at: usize, vb: &Vbios<'_>, from: usize, n: usize) -> Option<()> {
        let mut i = 0;
        while i < n {
            self.u8(at + i, vb.b(from + i)?)?;
            i += 1;
        }
        Some(())
    }
    /// Write a slice byte-by-byte at `at`.
    fn slice(&mut self, at: usize, bytes: &[u8]) -> Option<()> {
        let mut i = 0;
        while i < bytes.len() {
            self.u8(at + i, bytes[i])?;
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
            let byte = at + i / 8;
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

fn vfe(vb: &Vbios<'_>) -> Option<Vfe> {
    let at = vb.table(0x20)?;
    let mut v = Vfe {
        at,
        hdr: usize::from(vb.b(at + 1)?),
        var_sz: usize::from(vb.b(at + 2)?),
        var_n: usize::from(vb.b(at + 3)?),
        equ_sz: usize::from(vb.b(at + 4)?),
        equ_n: usize::from(vb.b(at + 5)?),
        ne: 0,
    };
    if v.var_sz < 22 || v.equ_sz < 24 || v.var_n > 16 {
        return None;
    }
    // [O] stock's count is every non-zero entry, and the serializers index entries
    // 0..count, which is only right for a table with no type-0 gaps (as on the reference
    // VBIOS). How stock lays out a sparse table is unknown, so refuse one. The dependency
    // masks are 64-bit.
    v.ne = contiguous_count(v.equ_n, |k| vb.b(v.equ(k)))?;
    if v.ne > 64 || contiguous_count(v.var_n, |k| vb.b(v.var(k))).is_none() {
        return None;
    }
    Some(v)
}
/// Number of leading non-zero type bytes among `n` entries; None if a non-zero entry
/// follows a zero one (a sparse table) or a read is out of bounds.
fn contiguous_count(n: usize, ty: impl Fn(usize) -> Option<u8>) -> Option<usize> {
    let mut count = 0;
    let mut gap = false;
    let mut k = 0;
    while k < n {
        if ty(k)? == 0 {
            gap = true;
        } else if gap {
            return None;
        } else {
            count += 1;
        }
        k += 1;
    }
    Some(count)
}

impl Vfe {
    fn var(&self, i: usize) -> usize {
        self.at + self.hdr + i * self.var_sz
    }
    fn equ(&self, i: usize) -> usize {
        self.at + self.hdr + self.var_n * self.var_sz + i * self.equ_sz
    }
}

/// Variables reading variable x (types 5/6 read bytes 9 and 10), transitively, incl. x.
fn var_dependents(vb: &Vbios<'_>, f: &Vfe, x: usize) -> Option<u32> {
    let mut s = 1u32 << x;
    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0;
        while i < f.var_n {
            let v = f.var(i);
            let t = vb.b(v)?;
            if s & (1 << i) == 0 && (t == 5 || t == 6) {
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

/// A quadratic's `next` byte links a summed chain: the chain from i as a mask.
fn eq_chain(vb: &Vbios<'_>, f: &Vfe, mut i: usize) -> Option<u64> {
    let mut m = 0u64;
    while i < f.ne && m & (1 << i) == 0 {
        m |= 1 << i;
        let e = f.equ(i);
        let next = vb.b(e + 2)?;
        if vb.b(e)? == 1 && next != 0xff {
            i = usize::from(next);
        } else {
            break;
        }
    }
    Some(m)
}

/// Equations reading a variable of `vars` directly (types 1/3, byte 1), or a min/max/
/// compare whose referenced equation's chain contains one.
fn eq_dependents(vb: &Vbios<'_>, f: &Vfe, vars: u32) -> Option<u64> {
    let mut d = 0u64;
    let mut i = 0;
    while i < f.ne {
        let e = f.equ(i);
        let t = vb.b(e)?;
        let var = u32::from(vb.b(e + 1)?);
        if (t == 1 || t == 3) && var < 32 && vars & (1 << var) != 0 {
            d |= 1 << i;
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
                2 => Some((vb.b(e + 11)?, vb.b(e + 12)?)),
                3 => Some((vb.b(e + 15)?, vb.b(e + 16)?)),
                _ => None,
            };
            if d & (1 << i) == 0 {
                if let Some((a, b)) = refs {
                    let mut hit = false;
                    for r in [usize::from(a), usize::from(b)] {
                        if r < f.ne && eq_chain(vb, f, r)? & d != 0 {
                            hit = true;
                        }
                    }
                    if hit {
                        d |= 1 << i;
                        changed = true;
                    }
                }
            }
            i += 1;
        }
    }
    Some(d)
}

/// GV100 fuse id -> (bitfield word = width << 8 | shift, register). [O] only the ids this
/// VBIOS uses; an unknown id refuses the group.
const FUSE: [(u8, u32, u32); 6] = [
    (0x07, 0x0b00, 0x214a8),
    (0x08, 0x0200, 0x214a0),
    (0x09, 0x0b00, 0x212d4),
    (0x0a, 0x0200, 0x214a4),
    (0x0e, 0x0300, 0x216ec),
    (0x0f, 0x0504, 0x216ec),
];

fn fuse(id: u8) -> Option<(u32, u32)> {
    let mut i = 0;
    while i < FUSE.len() {
        if FUSE[i].0 == id {
            return Some((FUSE[i].1, FUSE[i].2));
        }
        i += 1;
    }
    None
}

fn vfe_var<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let f = vfe(vb)?;
    const HDR: usize = 0x30;
    const STRIDE: usize = 0x1e0;
    let mut n = 0usize;
    let mut i = 0;
    while i < f.var_n {
        if vb.b(f.var(i))? != 0 {
            n += 1;
        }
        i += 1;
    }
    o.u32(0, 0x02 | 0xff << 8 | 0x19 << 16)?;
    o.u32(4, n as u32)?;
    o.mask_bits(8, n)?;
    o.u8(0x28, vb.b(f.at + 6)?)?;
    let mut i = 0;
    while i < f.var_n {
        let v = f.var(i);
        let t = vb.b(v)?;
        if t == 0 {
            i += 1;
            continue;
        }
        let e = HDR + i * STRIDE;
        let pmu_type = match t {
            0x02 => 9,
            0x03 => 8,
            0x04 => 7,
            0x05 => 2,
            0x06 => 3,
            _ => 0,
        };
        o.u32(e, pmu_type)?;
        o.copy(e + 4, vb, v + 1, 8)?;
        if t != 5 && t != 6 {
            let deps = var_dependents(vb, &f, i)?;
            o.u16(e + 0x0c, deps as u16)?;
            o.u64(e + 0x2c, eq_dependents(vb, &f, deps)?)?;
        }
        if t == 0x03 {
            o.u8(e + 0x13c, vb.b(v + 9)?)?;
            o.u32(e + 0x140, u32::from(vb.b(v + 10)?) << 5)?;
            o.u32(e + 0x144, u32::from(vb.b(v + 11)?) << 5)?;
            o.u32(e + 0x14c, 0x9600)?; // [O] constant, unexplained
        }
        if t == 0x05 || t == 0x06 {
            o.u8(e + 0x130, vb.b(v + 9)?)?;
            o.u8(e + 0x131, vb.b(v + 10)?)?;
        }
        if t == 0x04 {
            o.u16(e + 0x148, vb.u16(v + 13)?)?;
            o.u8(e + 0x14d, vb.b(v + 11)?)?;
            if vb.b(v + 12)? & 0x02 != 0 {
                o.u8(e + 0x144, 1)?;
                o.u8(e + 0x14c, 1)?;
            }
            o.u8(e + 0x14f, 1)?;
            o.u32(e + 0x154, vb.u32(v + 17)?)?;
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
    let mut mask = [0u8; 8];
    let mut i = 0;
    while i < f.ne {
        let v = f.equ(i);
        let t = vb.b(v)?;
        let pmu_type = match t {
            0x01 => 3,
            0x02 => 2,
            0x03 => 1,
            _ => {
                i += 1;
                continue;
            }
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
            0x01 => o.copy(e + 0x18, vb, v + 11, 12)?,
            0x02 => {
                o.u8(e + 0x18, vb.b(v + 13)? & 1)?;
                o.u16(e + 0x1a, u16::from(vb.b(v + 11)?))?;
                o.u16(e + 0x1c, u16::from(vb.b(v + 12)?))?;
            }
            _ => {
                o.u8(e + 0x18, vb.b(v + 17)?)?;
                o.u16(e + 0x1a, u16::from(vb.b(v + 15)?))?;
                o.u16(e + 0x1c, u16::from(vb.b(v + 16)?))?;
                o.copy(e + 0x20, vb, v + 11, 4)?;
            }
        }
        i += 1;
    }
    let mut k = 0;
    while k < 8 {
        o.u8(8 + k, mask[k])?;
        k += 1;
    }
    Some(())
}

// ------------------------------------------------------------------- PERF

fn vpstate<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let t = vb.table(0x38)?;
    const HDR: usize = 0x40;
    const STRIDE: usize = 0x110;
    let (hs, es, n, ss, sn) = (
        usize::from(vb.b(t + 1)?),
        usize::from(vb.b(t + 2)?),
        usize::from(vb.b(t + 3)?),
        usize::from(vb.b(t + 4)?),
        usize::from(vb.b(t + 5)?),
    );
    if ss < 4 || sn > 32 {
        return None;
    }
    o.u32(0, 0x02 | 0x03 << 8 | 0x1b << 16)?; // E255; byte 1 = 3 here [O]
    o.u32(4, n as u32)?;
    o.mask_bits(8, n)?;
    // [O] AMBIGUOUS named-vpstate array (16 x u8 at +0x28, 0xff = unset), see the tool.
    let mut k = 0;
    while k < 16 {
        let v = match k {
            0 => vb.b(t + 8)?,
            2 => vb.b(t + 7)?,
            15 => vb.b(t + 9)?,
            1 | 3 | 9 => vb.b(t + 6)?,
            _ => 0xff,
        };
        o.u8(0x28 + k, v)?;
        k += 1;
    }
    o.u8(0x38, n as u8)?;
    let mut rec = t + hs;
    let mut i = 0;
    while i < n {
        let e = HDR + i * STRIDE;
        o.u32(e, 3)?;
        let mut mask = 0u32;
        let mut d = 0;
        while d < sn {
            let sub = vb.u32(rec + es + d * ss)?;
            if sub != 0 {
                mask |= 1 << d;
                let (f, lo) = (sub & 0xfff, (sub >> 14) & 0x7ff);
                o.u32(e + 0x0c + d * 8, lo << 16 | f)?;
                o.u32(e + 0x10 + d * 8, f << 16 | f)?;
            }
            d += 1;
        }
        o.u32(e + 8, mask)?;
        rec += es + ss * sn;
        i += 1;
    }
    Some(())
}

fn pstate<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let t = vb.table(0x00)?;
    const HDR: usize = 0x10;
    const STRIDE: usize = 0x420;
    let (hs, bs, n, ss, sn) = (
        usize::from(vb.b(t + 1)?),
        usize::from(vb.b(t + 2)?),
        usize::from(vb.b(t + 3)?),
        usize::from(vb.b(t + 4)?),
        usize::from(vb.b(t + 5)?),
    );
    // Each sub-entry takes 12 bytes from +0x14 of its record: refuse a count that would
    // spill into the next record (the group-wide bounds check would not catch it).
    if bs < 3 || ss < 6 || n > 32 || 0x14 + sn * 12 > STRIDE {
        return None;
    }
    o.u32(0, 0x01 | 0x04 << 8 | 0x1c << 16)?; // E32; byte 1 = 4 here [O]
    o.u32(4, n as u32)?;
    let (mut mask, mut count, mut last) = (0u32, 0u8, 0xffu8);
    let mut rec = t + hs;
    let mut i = 0;
    while i < n {
        if vb.b(rec)? != 0xff {
            mask |= 1 << i;
            count += 1;
            last = i as u8;
            let e = HDR + i * STRIDE;
            o.u32(e, 3)?; // [O] type
            o.u32(e + 4, u32::from(vb.b(rec + 2)?))?;
            o.u32(e + 8, 0x480)?; // [O] constant, unexplained
            o.u32(e + 0x0c, 1)?; // [O] constant
            let mut d = 0;
            while d < sn {
                let sb = rec + bs + d * ss;
                let nom = u32::from(vb.u16(sb)?);
                let mm = vb.u32(sb + 2)?;
                if nom != 0 || mm != 0 {
                    let (lo, hi) = (mm & 0x3fff, (mm >> 14) & 0x3fff);
                    let k = if d < 8 { 1000 } else { 1 }; // [O] domain 8 is not a clock
                    o.u32(e + 0x14 + d * 12, nom * k)?;
                    o.u32(e + 0x18 + d * 12, lo * k)?;
                    o.u32(e + 0x1c + d * 12, hi * k)?;
                }
                d += 1;
            }
        }
        rec += bs + ss * sn;
        i += 1;
    }
    o.u32(8, mask)?;
    o.u8(0x0c, sn as u8)?;
    o.u8(0x0d, last)?; // [O] index of the (last) valid pstate
    o.u8(0x0e, count)
}

// ------------------------------------------------------------------- PMGR

fn i2c_dev<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let t = vb.dcb_i2c_devices()?;
    let (hs, n, es) = (
        usize::from(vb.b(t + 1)?),
        usize::from(vb.b(t + 2)?),
        usize::from(vb.b(t + 3)?),
    );
    let (mut k, mut mask) = (0usize, 0u32);
    let mut i = 0;
    while i < n {
        let d = t + hs + i * es;
        let ty = vb.b(d)?;
        if ty != 0xff {
            if k >= 32 {
                return None;
            }
            let e = 0x10 + k * 0x10;
            o.u32(e, u32::from(ty))?; // device type (0x4e INA3221, 0x45 ...)
            o.u8(e + 5, k as u8)?;
            o.u16(e + 6, u16::from(vb.b(d + 1)?))?; // 8-bit I2C address
            o.u32(e + 8, 0xc28)?; // [O] constants, unexplained
            o.u32(e + 0x0c, 2)?;
            mask |= 1 << k;
            k += 1;
        }
        i += 1;
    }
    o.e32_header(0x2a, k as u16, mask, 2) // [O] byte 6 = 2
}

fn pwr_equation<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let t = vb.table(0x40)?;
    let volt = vb.table(0x6c)?;
    let vmax = vb.u32(volt + usize::from(vb.b(volt + 1)?) + 12)?; // [O] volt device 0 max uV
    let (hs, es, n) = (
        usize::from(vb.b(t + 1)?),
        usize::from(vb.b(t + 2)?),
        usize::from(vb.b(t + 3)?),
    );
    if es < 25 || n > 32 {
        return None;
    }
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
                _ => {}
            }
        }
        i += 1;
    }
    o.e32_header(0x26, mask.count_ones() as u16, mask, 0)
}

fn pwr_sensor<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let t = vb.table(0x28)?;
    let i2c = vb.dcb_i2c_devices()?;
    let (ihs, in_, ies) = (
        usize::from(vb.b(i2c + 1)?),
        usize::from(vb.b(i2c + 2)?),
        usize::from(vb.b(i2c + 3)?),
    );
    let (hs, es, n) = (
        usize::from(vb.b(t + 1)?),
        usize::from(vb.b(t + 2)?),
        usize::from(vb.b(t + 3)?),
    );
    if es < 13 || n > 32 {
        return None;
    }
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
                    if dev >= in_ {
                        return None;
                    }
                    o.u32(e, u32::from(vb.b(i2c + ihs + dev * ies)?))?;
                    o.u32(e + 4, 0x1000)?;
                    // Three INA3221 channel records at +0x0e + 4c: u16 1 ([O] constant),
                    // then VBIOS bytes 5+2c / 6+2c; config word (VBIOS 11..12) at +0x1a.
                    // The PMU constructor (fw ~0x1165f) reads exactly these u16 offsets.
                    let mut c = 0;
                    while c < 3 {
                        o.u16(e + 0x0e + 4 * c, 1)?;
                        o.copy(e + 0x10 + 4 * c, vb, v + 5 + 2 * c, 2)?;
                        c += 1;
                    }
                    o.copy(e + 0x1a, vb, v + 11, 2)?;
                    // [O] stock 0x1000 (FXP4.12 1.0); [D] PMU firmware 0x116c8 executes
                    // `exit` (halts) when this u16 is zero. Source field still unknown.
                    o.u16(e + 0x24, 0x1000)?;
                }
                0x02 => {
                    o.u32(e, u32::from(vb.b(v + 1)?))?; // [O] ambiguous
                    o.u32(e + 4, 0x1000)?;
                    // [O] AMBIGUOUS on one card: +0x0c = vb[2], +0x0e = vb[12], +0x10 =
                    // vb[10], +0x14 = 0xa00007ef (not in the VBIOS), +0x20 = 0x1000,
                    // +0x30 = 0xff.
                    o.u8(e + 0x0c, vb.b(v + 2)?)?;
                    o.u8(e + 0x0e, vb.b(v + 12)?)?;
                    o.u8(e + 0x10, vb.b(v + 10)?)?;
                    o.u32(e + 0x14, 0xa000_07ef)?;
                    o.u32(e + 0x20, 0x1000)?;
                    o.u8(e + 0x30, 0xff)?;
                }
                _ => {}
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
    let t = vb.table(0x3c)?;
    let (hs, es, n) = (
        usize::from(vb.b(t + 1)?),
        usize::from(vb.b(t + 2)?),
        usize::from(vb.b(t + 3)?),
    );
    if hs < 4 || es < 16 || n > 32 {
        return None;
    }
    let (rel_es, rel_n) = if hs >= 6 {
        (usize::from(vb.b(t + 4)?), usize::from(vb.b(t + 5)?))
    } else {
        (0, 0)
    };
    if rel_n > 32 {
        return None;
    }

    let (mut mask, mut phys_mask) = (0u32, 0u32);
    let mut i = 0;
    while i < n {
        let v = t + hs + i * es;
        match vb.b(v)? {
            0x01 => {
                mask |= 1 << i;
                phys_mask |= 1 << i;
            }
            0x02 => {
                mask |= 1 << i;
                let (a, b) = (vb.b(v + 14)?, vb.b(v + 15)?);
                if a >= 32 || b >= 32 {
                    return None;
                }
            }
            _ => {}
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
        let rel_base = t + hs + n * es;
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
                    if ch >= 32 {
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
                let (a, b) = (vb.b(v + 14)?, vb.b(v + 15)?);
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

fn pwr_device<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let d = pwr_devices(vb)?;

    // Build direct relationship channel indices for computing transitive `dependentChMask`
    // (`+0x20`) of type-2 (SUMMATION) channels, matching stock 580.178.04 capture.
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
    }
    let mut dep_mask = [0u32; 32];
    if d.has_rel_table {
        let mut i = 0;
        while i < d.n {
            let v = d.t + d.hs + i * d.es;
            if vb.b(v)? == 0x02 {
                let (first, last) = (usize::from(vb.b(v + 14)?), usize::from(vb.b(v + 15)?));
                let mut j = first;
                while j <= last && j < d.rel_n {
                    if rel_ch[j] < 32 {
                        dep_mask[i] |= 1u32 << rel_ch[j];
                    }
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
    }

    let mut i = 0;
    while i < d.n {
        let v = d.t + d.hs + i * d.es;
        let ty = vb.b(v)?;
        if d.mask & 1 << i != 0 {
            let e = 0x30 + i * 0x150;
            o.u32(e, if ty == 0x01 { 3 } else { 1 })?;
            o.u32(e + 4, u32::from(vb.b(v + 1)?))?;
            o.u32(e + 0x0c, u32::from(vb.u16(v + 6)?))?;
            o.u32(e + 0x18, 0x1000)?; // FXP4.12 1.0 (+0x1c is 0 in stock V100 PCIe capture)
            o.u8(e + 0x30, vb.b(v + 14)?)?;
            o.u8(e + 0x31, vb.b(v + 15)?)?;
            if ty == 0x02 {
                let dm = if d.has_rel_table { dep_mask[i] } else { 3 };
                o.u32(e + 0x20, dm)?;
            }
        }
        i += 1;
    }

    o.e32_header(0x28, pwr_device_slots(d.mask), d.mask, 0)?;
    // Header extras verified against stock 580.178.04 super-surface captures (`0x203b0`):
    // +0x0c = 2 (PWR_MONITOR_TYPE_2X), +0x12 = 100 (samplingPeriodms), +0x14 = 1,
    // +0x18 = physicalChannelMask (type-1 channels: 0x03 SXM2, 0x833c PCIe),
    // +0x1c = low-8 channel mask (`d.mask & 0xff`: 0x83 SXM2, 0xff PCIe), +0x20..+0x24 = 5x 0xff.
    o.u32(0x0c, 2)?;
    o.u16(0x12, 100)?;
    o.u32(0x14, 1)?;
    o.u32(0x18, d.phys_mask)?;
    o.u32(0x1c, d.mask & 0xff)?;
    let mut k = 0;
    while k < 5 {
        o.u8(0x20 + k, 0xff)?;
        k += 1;
    }

    // Sub-group after the 32 channel slots (`0x30 + 32*0x150 = 0x2a30`, surface `0x22de0`):
    // PWR_CHRELATIONSHIP table. Stock 580.178.04 populates it from the VBIOS relationship
    // entries (`2b1d`: u8 type, u8 chIdx, i32 weight FXP4.12); PMU firmware 0x17a0f/0x17b3a
    // halts if this header (`01 ff ff 00`) is missing.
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

/// Reads the Total GPU Power (TGP) policy envelope `(min_mw, rated_mw, max_mw)` from the
/// VBIOS Power Policy Table 3.x (BIT `'P'` slot `0x2c`, header `+0x0a` = `tgpPolicyIdx`,
/// entry `+2/+6/+10` = `limitMin` / `limitRated` / `limitMax` in mW).
///
/// Verified against stock 580.178.04 BAR2 super-surface capture on Tesla V100-PCIE-32GB
/// (`0x1bcf0`: `tgpPolicyIdx = 2`, `100_000 / 250_000 / 250_000` mW). Returns `None` if
/// the table is absent, `tgpPolicyIdx` is unset/out-of-range, or limits fail sanity bounds.
pub fn pwr_policy_tgp_limits(vb: &Vbios<'_>) -> Option<(u32, u32, u32)> {
    let t = vb.table(0x2c)?;
    let (hs, es, n) = (
        usize::from(vb.b(t + 1)?),
        usize::from(vb.b(t + 2)?),
        usize::from(vb.b(t + 3)?),
    );
    if hs <= 0x0a || es < 14 || n > 32 {
        return None;
    }
    let tgp_idx = usize::from(vb.b(t + 0x0a)?);
    let v = crate::gpu::rom_bit::table_entry_offset(vb.rom.len(), t, hs, es, n, tgp_idx)?;
    let min_mw = vb.u32(v + 2)?;
    let rated_mw = vb.u32(v + 6)?;
    let max_mw = vb.u32(v + 10)?;
    if min_mw == 0 || min_mw > rated_mw || rated_mw > max_mw || max_mw > 1_000_000 {
        return None;
    }
    Some((min_mw, rated_mw, max_mw))
}

/// SKU-specific GV100 V/F, clock, and voltage envelope parsed directly from the card's own
/// VBIOS `BIT 'P'` tables (`VPSTATE` `0x38`, `PSTATE` `0x00`, `VOLT_DEVICE` `0x6c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv100VbiosVfProfile {
    /// Factory boost GPC clock in MHz from VBIOS `VPSTATE` (`boost` / `ratedTdp` entry).
    pub boost_gpc_mhz: u32,
    /// Base GPC clock in MHz from VBIOS `VPSTATE` (`base` entry) or P0 nominal.
    pub base_gpc_mhz: u32,
    /// Minimum P-state GPC clock floor in MHz from VBIOS `PSTATE` (e.g. `135 MHz` P8 floor).
    pub min_gpc_mhz: u32,
    /// Factory boost GPC NAFLL NDIV (`boost_gpc_mhz * 2 / 15`), clamped to
    /// `[MIN_SAFE_GPC_NDIV, MAX_SAFE_GPC_NDIV]` (`74..=204`, `555..=1530 MHz`).
    pub boost_gpc_ndiv: u16,
    /// Safe LOGIC rail floor in uV, clamped `>= pmu_volt::MIN_SAFE_VOLT_UV` (`650 mV`).
    pub volt_min_uv: u32,
    /// Safe LOGIC rail ceiling in uV, clamped `<= pmu_volt::MAX_SAFE_VOLT_UV` (`1,050 mV`).
    pub volt_max_uv: u32,
}

/// Extracts [`Gv100VbiosVfProfile`] from a GV100 VBIOS `BIT 'P'` token (`VPSTATE` `0x38`,
/// `PSTATE` `0x00`, `VOLT_DEVICE` `0x6c`) with strict compile-time safety clamping so every
/// V100 SKU (SXM2 16/32 GB = 1530 MHz, PCIe 16/32 GB = 1380 MHz, Titan V = 1455 MHz,
/// Quadro GV100 = 1530 MHz safe cap) selects its own VBIOS V/F target automatically.
pub fn extract_vbios_vf_profile(vb: &Vbios<'_>) -> Option<Gv100VbiosVfProfile> {
    let mut boost_gpc_mhz = 0u32;
    let mut base_gpc_mhz = 0u32;
    if let Some(t) = vb.table(0x38) {
        let (hs, es, n, ss, sn) = (
            usize::from(vb.b(t + 1)?),
            usize::from(vb.b(t + 2)?),
            usize::from(vb.b(t + 3)?),
            usize::from(vb.b(t + 4)?),
            usize::from(vb.b(t + 5)?),
        );
        if hs >= 10 && ss >= 4 && (1..=32).contains(&sn) {
            let stride = es.checked_add(ss.checked_mul(sn)?)?;
            let read_vp_gpc = |idx: u8| -> Option<u32> {
                let i = usize::from(idx);
                if i >= n {
                    return None;
                }
                let rec = t.checked_add(hs)?.checked_add(i.checked_mul(stride)?)?;
                let sub = vb.u32(rec.checked_add(es)?)?;
                let mhz = sub & 0xfff;
                (300..=2_500).contains(&mhz).then_some(mhz)
            };
            let rated_idx = vb.b(t + 6)?;
            let boost_idx = vb.b(t + 7)?;
            let base_idx = vb.b(t + 8)?;
            boost_gpc_mhz = read_vp_gpc(boost_idx)
                .or_else(|| read_vp_gpc(rated_idx))
                .unwrap_or(0);
            base_gpc_mhz = read_vp_gpc(base_idx).unwrap_or(0);
        }
    }

    let mut min_gpc_mhz = u32::MAX;
    let mut max_pstate_gpc_mhz = 0u32;
    if let Some(t) = vb.table(0x00) {
        let (hs, bs, n, ss, sn) = (
            usize::from(vb.b(t + 1)?),
            usize::from(vb.b(t + 2)?),
            usize::from(vb.b(t + 3)?),
            usize::from(vb.b(t + 4)?),
            usize::from(vb.b(t + 5)?),
        );
        if bs >= 3 && ss >= 6 && sn >= 1 && n <= 32 {
            let stride = bs.checked_add(ss.checked_mul(sn)?)?;
            let mut i = 0usize;
            while i < n {
                let rec = t.checked_add(hs)?.checked_add(i.checked_mul(stride)?)?;
                if vb.b(rec)? != 0xff {
                    let sb = rec.checked_add(bs)?;
                    let nom = u32::from(vb.u16(sb)?);
                    let mm = vb.u32(sb + 2)?;
                    let lo = mm & 0x3fff;
                    let hi = (mm >> 14) & 0x3fff;
                    if lo >= 100 && lo < min_gpc_mhz {
                        min_gpc_mhz = lo;
                    }
                    if (300..=2_500).contains(&hi) && hi > max_pstate_gpc_mhz {
                        max_pstate_gpc_mhz = hi;
                    }
                    if base_gpc_mhz == 0 && (300..=2_500).contains(&nom) {
                        base_gpc_mhz = nom;
                    }
                }
                i += 1;
            }
        }
    }

    if boost_gpc_mhz == 0 {
        boost_gpc_mhz = max_pstate_gpc_mhz;
    }
    if boost_gpc_mhz < 555 {
        return None;
    }
    if base_gpc_mhz == 0 {
        base_gpc_mhz = boost_gpc_mhz.min(1_290);
    }
    if min_gpc_mhz == u32::MAX {
        min_gpc_mhz = 135;
    }

    let mut volt_min_uv = crate::gpu::pmu_volt::MIN_SAFE_VOLT_UV;
    let mut volt_max_uv = crate::gpu::pmu_volt::MAX_SAFE_VOLT_UV;
    if let Some(volt) = vb.table(0x6c) {
        if let (Some(hs), Some(es), Some(n)) = (vb.b(volt + 1), vb.b(volt + 2), vb.b(volt + 3)) {
            if usize::from(es) >= 16 && n >= 1 {
                let e0 = volt + usize::from(hs);
                if let (Some(vmin), Some(vmax)) = (vb.u32(e0 + 8), vb.u32(e0 + 12)) {
                    if vmin > 0 && vmax > vmin {
                        volt_min_uv = crate::gpu::pmu_volt::clamp_safe_volt_uv(vmin);
                        volt_max_uv = crate::gpu::pmu_volt::clamp_safe_volt_uv(vmax);
                        if volt_max_uv < volt_min_uv {
                            volt_max_uv = crate::gpu::pmu_volt::MAX_SAFE_VOLT_UV;
                        }
                    }
                }
            }
        }
    }

    let raw_ndiv = ((boost_gpc_mhz.saturating_mul(2)).saturating_add(7)) / 15;
    let boost_gpc_ndiv = raw_ndiv.clamp(
        u32::from(crate::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV),
        u32::from(crate::gpu::gv100_p0_boost::MAX_SAFE_GPC_NDIV),
    ) as u16;

    Some(Gv100VbiosVfProfile {
        boost_gpc_mhz,
        base_gpc_mhz,
        min_gpc_mhz,
        boost_gpc_ndiv,
        volt_min_uv,
        volt_max_uv,
    })
}

/// Returns `true` iff a `PWR_POLICY` VBIOS entry (`vb_type = b0 & 0x0f`) is emitted into
/// PMU sub-group 0 (`TOTAL_GPU`, `PROP_LIMIT`, `HW_THRESHOLD`, `BALANCE`, `WORKLOAD_SINGLE_1X`).
const fn is_emitted_pwr_policy(vb_type: u8) -> bool {
    matches!(vb_type, 0x01 | 0x04 | 0x05 | 0x08 | 0x0a)
}

/// Returns `true` iff a `PWR_POLICY_RELATIONSHIP` VBIOS entry `(rty, rel_es)` is emitted
/// into PMU sub-group 1 (`WEIGHT` `0x01` or `BALANCE` `0x02` with `rel_es >= 10`).
const fn is_emitted_pwr_policy_rel(rty: u8, rel_es: usize) -> bool {
    rty == 0x01 || (rty == 0x02 && rel_es >= 10)
}

/// Returns `true` iff a `PWR_POLICY_TOTAL_GPU` entry enables static relationship slots
/// (`bEnable` at `b0[5]` or `bDyn` at `p2[11]`).
const fn total_gpu_has_static(b0: u8, p2: u32) -> bool {
    ((b0 >> 5) & 1) != 0 || ((p2 >> 11) & 1) != 0
}

/// Validates a single optional `PWR_POLICY_RELATIONSHIP` index (`0xff` = unused) against
/// the exact `emitted_rel_mask` produced for sub-group 1.
const fn validate_rel_slot(idx: u8, emitted_rel_mask: u32) -> Option<Option<usize>> {
    if idx == 0xff {
        return Some(None);
    }
    let u = idx as usize;
    if u < 32 && (emitted_rel_mask & (1u32 << u)) != 0 {
        Some(Some(u))
    } else {
        None
    }
}

/// Decodes and validates a `PWR_POLICY_PROP_LIMIT` / `BALANCE` relationship index range `[first..=last]`
/// against the exact `emitted_rel_mask` produced for sub-group 1.
/// - Returns `Some(None)` when either endpoint is `0xff` or `first > last` (no relationships).
/// - Returns `Some(Some((first, count)))` when every slot in `[first..=last]` (including
///   `0..=0` -> count 1) is present in `emitted_rel_mask`.
/// - Returns `None` when the decoded range references a missing or unemitted relationship slot.
const fn validate_prop_limit_range(
    first: u8,
    last: u8,
    emitted_rel_mask: u32,
) -> Option<Option<(u8, u8)>> {
    if first == 0xff || last == 0xff || first > last {
        return Some(None);
    }
    let cnt = last - first + 1;
    let mut offset = 0u8;
    while offset < cnt {
        let ru = (first as usize) + (offset as usize);
        if ru >= 32 || (emitted_rel_mask & (1u32 << ru)) == 0 {
            return None;
        }
        offset += 1;
    }
    Some(Some((first, cnt)))
}

/// Outcome of parsing VBIOS BIT `'P'` Fan Cooler (`0x58`) and Fan Policy (`0x5c`) tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VbiosFanParseResult {
    /// Valid active Fan Cooler and Fan Policy tables were decoded into `cfg`.
    Active,
    /// Well-formed VBIOS explicitly declares no active coolers or policies (e.g. passive Tesla
    /// V100 with zero table pointers or disabled entries).
    ConfirmedPassive,
    /// Malformed, truncated, out-of-bounds, or unsupported-version VBIOS fan tables.
    /// Callers must disable fan controls WITHOUT treating the board as confirmed passive or
    /// discarding any pending hardware override recovery record.
    ParseFailed,
}

fn parse_fan_table_slice<'a>(
    vb: &Vbios<'a>,
    offset: usize,
    min_es: usize,
) -> Option<(&'a [u8], usize, usize, usize)> {
    let (ver, hs, es, n) = (
        vb.b(offset)?,
        usize::from(vb.b(offset + 1)?),
        usize::from(vb.b(offset + 2)?),
        usize::from(vb.b(offset + 3)?),
    );
    if (ver & 0xf0) != 0x10 || hs < 4 || es < min_es || n > 32 {
        return None;
    }
    let slice = crate::gpu::rom_bit::table_slice(vb.rom, offset, hs, es, n)?;
    Some((slice, hs, es, n))
}

/// Parses VBIOS Fan Cooler Table 1.0 (BIT `'P'` slot `0x58`, `_nv013029rm`) and
/// optional Fan Policy Table 1.0 (BIT `'P'` slot `0x5c`, `_nv013030rm`) into `cfg` in place.
///
/// Distinguishes [`VbiosFanParseResult::ConfirmedPassive`] (well-formed VBIOS with absent/zero
/// tables or disabled cooler entries) from [`VbiosFanParseResult::ParseFailed`] (malformed or
/// truncated headers/tables) so a parse failure never clears pending fan-override recovery.
#[inline(never)]
pub fn parse_fan_tables_into(
    vb: &Vbios<'_>,
    cfg: &mut crate::gpu::fan_cooler::VbiosFanConfig,
) -> VbiosFanParseResult {
    use crate::gpu::fan_cooler::{
        pct_to_fxp16_16, PwmSource, COOLER_IDX_SLOTS, COOLER_TYPE_ACTIVE_PWM,
        COOLER_TYPE_ACTIVE_PWM_TACH_CORR, FXP4_12_ONE, MAX_FAN_SLOTS,
        POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM,
    };

    cfg.reset_in_place();
    let cooler_ptr = match vb.table_ptr_status(0x58) {
        Ok(ptr) => ptr,
        Err(()) => return VbiosFanParseResult::ParseFailed,
    };
    let policy_table = match vb.table_ptr_status(0x5c) {
        Ok(Some(pt)) => match parse_fan_table_slice(vb, pt, 33) {
            Some(parsed) => Some(parsed),
            None => return VbiosFanParseResult::ParseFailed,
        },
        Ok(None) => None,
        Err(()) => return VbiosFanParseResult::ParseFailed,
    };
    let Some(t) = cooler_ptr else {
        return VbiosFanParseResult::ConfirmedPassive;
    };
    let Some((cooler_tbl, hs, es, n)) = parse_fan_table_slice(vb, t, 22) else {
        return VbiosFanParseResult::ParseFailed;
    };

    if hs >= 8 {
        let mut k = 0;
        while k < COOLER_IDX_SLOTS {
            cfg.cooler_idx[k] = cooler_tbl[4 + k];
            k += 1;
        }
    }

    let mut any_unrecognized_cooler = false;
    let mut i = 0;
    while i < n {
        let off = hs + i * es;
        let ty = cooler_tbl[off];
        let flags = cooler_tbl[off + 1];
        let param0 = crate::le::idx::u32(cooler_tbl, off + 2);
        let param1 = crate::le::idx::u32(cooler_tbl, off + 6);
        let param2 = crate::le::idx::u32(cooler_tbl, off + 10);
        let param3 = crate::le::idx::u32(cooler_tbl, off + 14);
        let param4 = crate::le::idx::u32(cooler_tbl, off + 18);
        let param5 = (es >= 26).then(|| crate::le::idx::u32(cooler_tbl, off + 22));

        if i < MAX_FAN_SLOTS
            && (ty == COOLER_TYPE_ACTIVE_PWM || ty == COOLER_TYPE_ACTIVE_PWM_TACH_CORR)
        {
            let pwm_min_pct = ((param0 & 0xff) as u8).min(100);
            let pwm_max_pct = (((param0 >> 8) & 0xff) as u8).min(100);
            let tach_gpio_func = ((param0 >> 16) & 0xff) as u8;
            let tach_rate = ((param0 >> 24) & 0xff) as u8;
            let raw_scaling = (param1 & 0xffff) as u16;
            let scaling = if raw_scaling == 0 {
                FXP4_12_ONE
            } else {
                raw_scaling
            };
            let offset = ((param1 >> 16) & 0xffff) as u16;
            let pwm_gpio_func = (param2 & 0xff) as u8;
            let freq_hz = (param2 >> 8) & 0x00ff_ffff;
            let rpm_min = (param3 & 0xffff) as u16;
            let rpm_max = ((param3 >> 16) & 0xffff) as u16;
            let max_fan_min_hold_time_ms = ((param4 >> 16) & 0xffff) as u16;
            // Stock `_nv013029rm` (`0x2b4224`/`0x2b4390`): absent `param5` (`es < 26`) leaves `maxFanPwm = 0`.
            let max_fan_pwm_pct = param5.map_or(0u8, |p5| (((p5 >> 8) & 0xff) as u8).min(100));
            // Stock `_nv013029rm` (`0x2b4258..0x2b4293`): `propGain` (`SFXP16.16` low 16 bits,
            // `param4[15:0]`) and unsigned `pwmFloorLimitOffset` (`param5[7:0]`) are decoded only
            // for `ACTIVE_PWM_TACH_CORR` (2).
            let (prop_gain, pwm_floor_offset_pct) = if ty == COOLER_TYPE_ACTIVE_PWM_TACH_CORR {
                let floor = param5.map_or(0u8, |p5| ((p5 & 0xff) as u8).min(100));
                ((param4 & 0xffff) as u16, floor)
            } else {
                (0u16, 0u8)
            };

            let pwm_gpio = vb.dcb_gpio_lookup(pwm_gpio_func);
            let (gpio_pin, gpio_sci_fan_eligible, pwm_source, pwm_source_resolved, pwm_inverted) =
                match pwm_gpio {
                    Some((g, gpio_ver)) => {
                        // On DCB 4.0, `g.mode` is a 2-bit mode field (not 8-bit `outHwEnum`).
                        let src = if gpio_ver == 0x41 {
                            PwmSource::from_out_hw_enum(g.mode)
                        } else {
                            None
                        };
                        let sci_fan_eligible = g.pin == crate::gpu::fan_cooler::SCI_FAN_GPIO_PIN
                            && g.off_enable != 0
                            && g.on_enable != 0;
                        (
                            g.pin,
                            sci_fan_eligible,
                            src.unwrap_or(PwmSource::ThermPwm),
                            src.is_some(),
                            // Stock `_nv030016rm` (`gpioIsActiveLow`): `on_data == 0` only (handles
                            // active-low open-drain pins where `off_data == 0` as well).
                            g.on_data == 0,
                        )
                    }
                    None => (0xff, false, PwmSource::ThermPwm, false, false),
                };
            let tach_gpio_pin = vb
                .dcb_gpio_lookup(tach_gpio_func)
                .map_or(0xff, |(g, _)| g.pin);
            // Stock `_nv027034rm` (`0x464bb9..0x464be0`): clear `bTachSupported` if DCB pin lookup fails.
            let tach_supported = tach_gpio_func != 0xff && tach_gpio_pin != 0xff && tach_rate > 0;

            let c = &mut cfg.coolers[i];
            c.active = true;
            c.cooler_type = ty;
            c.flags = flags;
            c.pwm_min_pct = pwm_min_pct;
            c.pwm_max_pct = pwm_max_pct;
            c.tach_supported = tach_supported;
            c.tach_gpio_pin = tach_gpio_pin;
            c.tach_rate = tach_rate;
            c.scaling = scaling;
            c.offset = offset;
            c.gpio_pin = gpio_pin;
            c.gpio_sci_fan_eligible = gpio_sci_fan_eligible;
            c.pwm_source = pwm_source;
            c.pwm_source_resolved = pwm_source_resolved;
            c.pwm_inverted = pwm_inverted;
            c.freq_hz = freq_hz;
            c.rpm_min = rpm_min;
            c.rpm_max = rpm_max;
            c.prop_gain = prop_gain;
            c.max_fan_min_hold_time_ms = max_fan_min_hold_time_ms;
            c.pwm_floor_offset_pct = pwm_floor_offset_pct;
            c.max_fan_pwm_pct = max_fan_pwm_pct;
        } else if ty != 0 {
            any_unrecognized_cooler = true;
        }
        i += 1;
    }

    let cooler_mask = cfg.cooler_mask();
    if cooler_mask == 0 {
        cfg.reset_in_place();
        return if any_unrecognized_cooler {
            VbiosFanParseResult::ParseFailed
        } else {
            VbiosFanParseResult::ConfirmedPassive
        };
    }
    if hs < 8 {
        let mut first = 0;
        while first < MAX_FAN_SLOTS {
            if cfg.coolers[first].active {
                cfg.cooler_idx[0] = first as u8;
                break;
            }
            first += 1;
        }
    } else {
        // Sanitize header `coolerIdx[4]` against tracked `cooler_mask` (`_nv027043rm`).
        let mut k = 0;
        while k < COOLER_IDX_SLOTS {
            let idx = cfg.cooler_idx[k];
            if idx != 0xff
                && (usize::from(idx) >= MAX_FAN_SLOTS || (cooler_mask & (1u32 << idx)) == 0)
            {
                cfg.cooler_idx[k] = 0xff;
            }
            k += 1;
        }
    }

    // Stock `_nv027163rm` (`0x46ddff..0x46de87`) + `_nv013030rm` (`0x2b46b0..0x2b4989`):
    // Fan Policy Table 1.0 (`0x5c`) is mandatory for OBJFAN activation; missing/empty table
    // disables Fan 2.0/3.0 completely.
    let Some((policy_tbl, phs, pes, pn)) = policy_table else {
        cfg.reset_in_place();
        return VbiosFanParseResult::ConfirmedPassive;
    };
    if phs >= 5 {
        cfg.acoustic_policy_idx = policy_tbl[4];
    }
    if phs >= 6 {
        cfg.memory_policy_idx = policy_tbl[5];
    }

    let mut j = 0;
    while j < pn {
        let off = phs + j * pes;
        let pty = policy_tbl[off];
        let pflags = policy_tbl[off + 1];
        let cooler_idx = policy_tbl[off + 2];
        let sampling_period_ms = crate::le::idx::u16(policy_tbl, off + 3);
        let d0 = crate::le::idx::u32(policy_tbl, off + 5);
        let d1 = crate::le::idx::u32(policy_tbl, off + 9);
        let d2 = crate::le::idx::u32(policy_tbl, off + 13);
        let d3 = crate::le::idx::u32(policy_tbl, off + 17);
        let d4 = crate::le::idx::u32(policy_tbl, off + 21);
        let d5 = crate::le::idx::u32(policy_tbl, off + 25);
        let d6 = crate::le::idx::u32(policy_tbl, off + 29);
        if j < MAX_FAN_SLOTS
            && pty == POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM
            && usize::from(cooler_idx) < MAX_FAN_SLOTS
            && (cooler_mask & (1u32 << cooler_idx)) != 0
        {
            let p = &mut cfg.policies[j];
            p.active = true;
            p.policy_type = pty;
            p.cooler_idx = cooler_idx;
            p.sampling_period_ms = sampling_period_ms;
            p.use_pwm = (pflags & 1) == 0;
            p.fan_stop_supported = (pflags & 2) != 0;
            p.ctrl.iir_gain_min = d0 & 0xffff;
            p.ctrl.iir_gain_max = d0 >> 16;
            p.ctrl.iir_gain_short_term = d1 & 0xffff;
            p.ctrl.iir_filter_power = ((d1 >> 16) & 0xff) as u8;
            p.ctrl.iir_long_term_sampling_ratio = ((d1 >> 24) & 0xff) as u8;
            p.ctrl.iir_filter_lower_hysteresis = (d2 >> 16) << 3;
            p.ctrl.iir_filter_upper_hysteresis = (d2 & 0xffff) << 3;
            p.ctrl.curve_pwm[0] = pct_to_fxp16_16((d3 & 0xff) as u8);
            p.ctrl.curve_pwm[1] = pct_to_fxp16_16(((d3 >> 8) & 0xff) as u8);
            p.ctrl.curve_pwm[2] = pct_to_fxp16_16(((d3 >> 16) & 0xff) as u8);
            p.ctrl.curve_tj[0] = (d4 & 0xffff) << 3;
            p.ctrl.curve_rpm[0] = d4 >> 16;
            p.ctrl.curve_tj[1] = (d5 & 0xffff) << 3;
            p.ctrl.curve_rpm[1] = d5 >> 16;
            p.ctrl.curve_tj[2] = (d6 & 0xffff) << 3;
            p.ctrl.curve_rpm[2] = d6 >> 16;
            p.ctrl.fan_stop_enable = p.fan_stop_supported && (pflags & 4) != 0;
            if pes >= 53 {
                let d7 = crate::le::idx::u32(policy_tbl, off + 33);
                let d8 = crate::le::idx::u32(policy_tbl, off + 37);
                let d9 = crate::le::idx::u32(policy_tbl, off + 41);
                let d10 = crate::le::idx::u32(policy_tbl, off + 45);
                let d11 = crate::le::idx::u32(policy_tbl, off + 49);
                p.ctrl.fan_stop_lower_limit = (d7 & 0xffff) << 3;
                p.ctrl.fan_stop_upper_limit = (d7 >> 16) << 3;
                p.ctrl.fan_stop_lower_hysteresis = d8;
                p.ctrl.fan_stop_upper_hysteresis = d9;
                p.ctrl.fan_stop_iir_gain_power = d10 & 0xffff;
                p.fan_stop_power_min_hold_time_ms = (d10 >> 16) as u16;
                p.fan_stop_pwr_topology_idx = (d11 & 0xff) as u8;
            } else {
                p.fan_stop_power_min_hold_time_ms = 0;
                p.fan_stop_pwr_topology_idx = 0xff;
            }
            p.therm_ch_idx = if pes > 53 { policy_tbl[off + 53] } else { 0xff };
        }
        j += 1;
    }

    let policy_mask = cfg.policy_mask();
    if policy_mask == 0 {
        cfg.reset_in_place();
        return if pn == 0 {
            VbiosFanParseResult::ConfirmedPassive
        } else {
            VbiosFanParseResult::ParseFailed
        };
    }
    if cfg.acoustic_policy_idx != 0xff
        && (usize::from(cfg.acoustic_policy_idx) >= MAX_FAN_SLOTS
            || (policy_mask & (1u32 << cfg.acoustic_policy_idx)) == 0)
    {
        cfg.acoustic_policy_idx = 0xff;
    }
    if cfg.memory_policy_idx != 0xff
        && (usize::from(cfg.memory_policy_idx) >= MAX_FAN_SLOTS
            || (policy_mask & (1u32 << cfg.memory_policy_idx)) == 0)
    {
        cfg.memory_policy_idx = 0xff;
    }

    VbiosFanParseResult::Active
}

/// Convenience wrapper around [`parse_fan_tables_into`] returning an owned [`VbiosFanConfig`].
#[cfg(test)]
pub fn parse_fan_tables(vb: &Vbios<'_>) -> Option<crate::gpu::fan_cooler::VbiosFanConfig> {
    let mut cfg = crate::gpu::fan_cooler::VbiosFanConfig::EMPTY;
    (parse_fan_tables_into(vb, &mut cfg) == VbiosFanParseResult::Active).then_some(cfg)
}

#[inline(never)]
fn pwr_policy<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    // Exact R580 `PWR_POLICY` v3x (`_nv013039rm`, `_nv053492rm`, `_nv053499rm`, `_nv053539rm`,
    // `_nv053620rm`, `_nv015717rm`, `_nv053706rm`, `_nv015866rm`): all three sub-groups
    // (`PWR_POLICY`, `PWR_POLICY_RELATIONSHIP`, `PWR_VIOLATION`) are packed consecutively in
    // `BIT 'P' +0x2c`.
    let t = vb.table(0x2c)?;
    let (hs, es, n) = (
        usize::from(vb.b(t + 1)?),
        usize::from(vb.b(t + 2)?),
        usize::from(vb.b(t + 3)?),
    );
    if hs < 0x1f || es < 42 || n > 32 {
        return None;
    }
    let rel_es = usize::from(vb.b(t + 8)?);
    let rel_n = usize::from(vb.b(t + 9)?);
    if rel_n > 32 || (rel_n > 0 && rel_es < 4) {
        return None;
    }
    if !vb.table_fits(t, hs, es, n) {
        return None;
    }
    let rel_base = t + hs + n * es;
    if !vb.table_fits(rel_base, 0, rel_es, rel_n) {
        return None;
    }

    // Precompute the emitted `PWR_POLICY` slot mask so embedded relationships can validate
    // their target policy indices before counting `numLimitInputs` or serializing sub-group 1.
    let mut emitted_pol_mask = 0u32;
    let mut p = 0usize;
    while p < n {
        let v = t + hs + p * es;
        if is_emitted_pwr_policy(vb.b(v)? & 0x0f) {
            emitted_pol_mask |= 1u32 << p;
        }
        p += 1;
    }

    // Map serializable embedded relationship indices -> target policy index (`_nv015721rm`),
    // using the exact same slot and target-policy predicate as sub-group 1 so neither
    // `numLimitInputs` nor policy references can point to skipped or unemitted slots.
    let mut rel_pol = [0xffu8; 32];
    let mut emitted_rel_mask = 0u32;
    let mut r = 0usize;
    while r < rel_n {
        let ra = rel_base + r * rel_es;
        let rty = vb.b(ra)? & 0x0f;
        let target_pol = vb.b(ra + 1)?;
        let target_ok =
            usize::from(target_pol) < 32 && (emitted_pol_mask & (1u32 << target_pol)) != 0;
        let sec_ok = if rty == 0x02 && rel_es >= 10 {
            let sec_pol = vb.b(ra + 2)?;
            sec_pol == 0xff
                || (usize::from(sec_pol) < 32 && (emitted_pol_mask & (1u32 << sec_pol)) != 0)
        } else {
            true
        };
        if is_emitted_pwr_policy_rel(rty, rel_es) && target_ok && sec_ok {
            emitted_rel_mask |= 1u32 << r;
            rel_pol[r] = target_pol;
        }
        r += 1;
    }

    // Compute per-policy `numLimitInputs` (`_nv053485rm`, `_nv015721rm`):
    // every active policy starts at 1 (self), plus +1 on `rel[r].policyIdx` for `TOTAL_GPU`'s
    // `coreRelIdx` (`v[15]`) and each relationship in `PROP_LIMIT`'s valid `[v[14]..=v[15]]`.
    let mut num_inputs = [1u8; 32];
    let mut i = 0usize;
    while i < n {
        let v = t.checked_add(hs)?.checked_add(i.checked_mul(es)?)?;
        let b0 = vb.b(v)?;
        let vb_type = b0 & 0x0f;
        if vb_type == 0x01 {
            validate_rel_slot(vb.b(v + 14)?, emitted_rel_mask)?;
            if let Some(core_rel) = validate_rel_slot(vb.b(v + 15)?, emitted_rel_mask)? {
                let target = usize::from(rel_pol[core_rel]);
                if target < 32 {
                    num_inputs[target] = num_inputs[target].checked_add(1)?;
                }
            }
            if total_gpu_has_static(b0, vb.u32(v + 22)?) {
                validate_rel_slot(vb.b(v + 16)?, emitted_rel_mask)?;
                validate_rel_slot(vb.b(v + 17)?, emitted_rel_mask)?;
            }
        } else if vb_type == 0x04 {
            if let Some((first, cnt)) =
                validate_prop_limit_range(vb.b(v + 14)?, vb.b(v + 15)?, emitted_rel_mask)?
            {
                let mut offset = 0u8;
                while offset < cnt {
                    let ru = usize::from(first + offset);
                    let target = usize::from(rel_pol[ru]);
                    if target < 32 {
                        num_inputs[target] = num_inputs[target].checked_add(1)?;
                    }
                    offset += 1;
                }
            }
        } else if vb_type == 0x08 {
            validate_prop_limit_range(vb.b(v + 14)?, vb.b(v + 15)?, emitted_rel_mask)?;
        }
        i += 1;
    }

    // Sub-group 0: `PWR_POLICY` (`0xa0 + i * 0x1e0`).
    let mut mask = 0u32;
    let mut dom_grp_mask = 0u32;
    let mut limit_mask = 0u32;
    let mut balance_mask = 0u32;
    let mut i = 0usize;
    while i < n {
        let v = t.checked_add(hs)?.checked_add(i.checked_mul(es)?)?;
        let b0 = vb.b(v)?;
        let vb_type = b0 & 0x0f;
        let pmu_type = match vb_type {
            0x01 => 0x00u32, // TOTAL_GPU
            0x04 => 0x03u32, // PROP_LIMIT
            0x05 => 0x04u32, // HW_THRESHOLD
            0x08 => 0x09u32, // BALANCE
            0x0a => 0x0bu32, // WORKLOAD_SINGLE_1X
            _ => {
                i += 1;
                continue;
            }
        };
        let bit = 1u32 << i;
        mask |= bit;
        let ch_idx = vb.b(v + 1)?;
        let d0 = vb.u32(v + 2)?; // limitMin
        let d1 = vb.u32(v + 6)?; // limitRated
        let d2 = vb.u32(v + 10)?; // limitMax
        let p0 = vb.u32(v + 14)?;
        let p1 = vb.u32(v + 18)?;
        let p2 = vb.u32(v + 22)?;
        let p3 = vb.u32(v + 26)?;
        let d7 = vb.u32(v + 30)?; // limitBatt
        let b34 = vb.b(v + 34)?;
        let sample_mult = match vb.b(v + 41)? {
            0 => 1,
            s => s,
        };
        let limit_batt = if d7 == 0 { u32::MAX } else { d7 };

        let e = 0xa0 + i * 0x1e0;
        o.u32(e, pmu_type)?;
        o.u8(e + 4, ch_idx)?;
        o.u8(e + 5, num_inputs[i])?;
        o.u8(e + 6, (b0 >> 4) & 1)?; // limitUnit (0=mW, 1=mA)
        o.u8(e + 7, sample_mult)?;
        // Exact `_nv053570rm` / `_nv053533rm`: +0x08=min, +0x0c=max, +0x10=rated.
        o.u32(e + 0x08, d0)?;
        o.u32(e + 0x0c, d2)?;
        o.u32(e + 0x10, d1)?;
        o.u32(e + 0x14, limit_batt)?;
        o.u32(e + 0x18, limit_batt)?;
        // `limitArbCurr` (`_nv053495rm` / `_nv053570rm`): initialized & cascaded from `limitRated` (`d1`).
        o.u32(e + 0x1c, 0x100)?;
        o.u32(e + 0x20, d1)?;
        o.u32(e + 0x24, d1)?;
        o.u32(e + 0x28, 0xfe)?;
        o.u32(e + 0x2c, d1)?;
        // `limitArbOutput` (`_nv053495rm` / `_nv053570rm`): cascaded from `limitBatt`.
        o.u32(e + 0x68, 0x100)?;
        o.u32(e + 0x6c, limit_batt)?;
        o.u32(e + 0x70, d7)?;
        o.u32(e + 0x74, 0xfe)?;
        o.u32(e + 0x78, limit_batt)?;
        // Integral control block (`+0xb4..+0xb9`, `_nv013039rm` / `_nv053570rm`).
        if (b34 & 0x02) != 0 {
            o.copy(e + 0xb4, vb, v + 35, 6)?;
        }
        let filter_type = (b34 >> 2) & 0x0f;
        if filter_type != 0 && es >= 43 {
            o.u8(e + 0xba, filter_type)?;
            o.u8(e + 0xbb, vb.b(v + 42)?)?;
        }

        match vb_type {
            0x01 => {
                // TOTAL_GPU (`_nv015634rm`, `_nv053579rm`, `_nv053576rm`, `_nv053561rm`).
                limit_mask |= bit;
                let b_use_inflection = (b0 >> 6) & 1;
                o.u8(e + 0xf1, (p0 & 0xff) as u8)?; // fbRelIdx
                o.u8(e + 0xf2, ((p0 >> 8) & 0xff) as u8)?; // coreRelIdx
                o.u8(e + 0xf3, b_use_inflection)?;
                o.u32(e + 0xf4, if b_use_inflection != 0 { p2 & 0xff } else { p1 })?;
                o.u32(e + 0xf8, p3)?;
                let b_enable = (b0 >> 5) & 1;
                let b_dyn = ((p2 >> 11) & 1) as u8;
                let has_static = total_gpu_has_static(b0, p2);
                let rel0 = if has_static {
                    ((p0 >> 16) & 0xff) as u16
                } else {
                    0xffff
                };
                let rel1 = if has_static {
                    ((p0 >> 24) & 0xff) as u16
                } else {
                    0xffff
                };
                let rmin = if b_dyn != 0 {
                    ((p2 >> 12) & 0xffff) as u16
                } else {
                    0x1000
                };
                let rmax = 0x1000u16;
                o.u8(e + 0x10d, b_enable)?;
                o.u8(e + 0x10e, if b_enable != 0 { b0 >> 7 } else { 0 })?;
                o.u16(e + 0x110, rel0)?;
                o.u16(e + 0x112, rel1)?;
                o.u8(e + 0x114, b_dyn)?;
                o.u16(e + 0x116, rmin)?;
                o.u16(e + 0x118, rmax)?;
                o.u32(e + 0x138, u32::from(rmin))?;
                o.u32(e + 0x13c, u32::from(rmin))?;
                o.u32(e + 0x184, u32::from(rmax))?;
                o.u32(e + 0x188, u32::from(rmax))?;
            }
            0x04 => {
                // PROP_LIMIT (`_nv015632rm`).
                limit_mask |= bit;
                let first = (p0 & 0xff) as u8;
                let last = ((p0 >> 8) & 0xff) as u8;
                let cnt =
                    validate_prop_limit_range(first, last, emitted_rel_mask)?.map_or(0, |(_, c)| c);
                o.u8(e + 0xc8, first)?;
                o.u8(e + 0xc9, cnt)?;
                o.u8(e + 0xca, ((p0 >> 16) & 1) as u8)?;
            }
            0x05 => {
                // HW_THRESHOLD (`_nv053536rm`).
                limit_mask |= bit;
                let use_low = ((p0 >> 16) & 1) as u8;
                let use_pcie = ((p0 >> 17) & 1) as u8;
                o.u8(e + 0xc8, (p0 & 0xff) as u8)?;
                o.u8(
                    e + 0xc9,
                    if use_low != 0 {
                        ((p0 >> 8) & 0xff) as u8
                    } else {
                        0
                    },
                )?;
                o.u8(e + 0xca, use_low)?;
                o.u16(
                    e + 0xcc,
                    if use_low != 0 {
                        (p1 & 0xffff) as u16
                    } else {
                        0
                    },
                )?;
                o.u8(e + 0xce, use_pcie)?;
                o.u8(
                    e + 0xcf,
                    if use_pcie != 0 {
                        ((p0 >> 24) & 0xff) as u8
                    } else {
                        0xff
                    },
                )?;
            }
            0x08 => {
                // BALANCE (`_nv015622rm`).
                balance_mask |= bit;
                o.u8(e + 0xc8, (p0 & 0xff) as u8)?;
                o.u8(e + 0xc9, ((p0 >> 8) & 0xff) as u8)?;
            }
            0x0a => {
                // WORKLOAD_SINGLE_1X (`_nv015640rm`, `_nv053534rm`, `_nv053580rm`).
                dom_grp_mask |= bit;
                o.u8(e + 0xc8, (b0 >> 5) & 1)?;
                o.u32(e + 0xcc, p3)?;
                o.u8(e + 0xd2, 0xff)?;
                o.u8(e + 0xd4, (b34 >> 6) & 1)?;
                o.u8(e + 0xd5, (p1 & 0xff) as u8)?;
                o.u16(e + 0xd6, (p0 & 0xffff) as u16)?;
                o.u16(e + 0xd8, ((p0 >> 16) & 0xffff) as u16)?;
                o.u8(e + 0xdd, b0 >> 7)?;
                o.u32(e + 0xe4, 0x94)?;
                o.u8(e + 0xe8, ch_idx)?;
                o.u8(e + 0xe9, ((p1 >> 8) & 0xff) as u8)?;
                o.u16(e + 0xea, (p2 & 0xffff) as u16)?;
            }
            _ => {}
        }
        i += 1;
    }

    // Group header (`0xa0` B, `_nv053499rm`).
    o.e32_header(0x29, pwr_device_slots(mask), mask, 0)?;
    o.u8(0x0c, vb.b(t)?)?;
    o.u8(0x0d, 1)?;
    o.u8(0x0e, 1)?;
    o.u8(0x10, vb.b(t + 0x1e)?)?;
    let mut k = 0x11;
    while k < 0x24 {
        o.u8(k, 0xff)?;
        k += 1;
    }
    let sem0 = vb.b(t + 0x0b)?;
    let sem1 = vb.b(t + 0x0a)?;
    let sem2 = vb.b(t + 0x0c)?;
    let sem3 = vb.b(t + 0x0d)?;
    let sem4 = if hs >= 33 { vb.b(t + 0x1f)? } else { 0xff };
    let sem5 = if hs >= 33 { vb.b(t + 0x20)? } else { 0xff };
    let sem6 = if hs >= 34 { vb.b(t + 0x21)? } else { 0xff };
    let sem7 = if hs >= 37 { vb.b(t + 0x24)? } else { 0xff };
    let sem8 = if hs >= 39 { vb.b(t + 0x26)? } else { 0xff };
    o.u8(0x11, sem0)?;
    o.u8(0x12, sem1)?;
    o.u8(0x13, sem2)?;
    o.u8(0x14, sem3)?;
    o.u8(0x15, sem4)?;
    o.u8(0x16, sem5)?;
    o.u8(0x17, sem6)?;
    o.u8(0x18, sem7)?;
    o.u8(0x19, sem8)?;
    let mut ceil_mask = 0u32;
    if sem4 < 32 {
        ceil_mask |= 1u32 << sem4;
    }
    if sem5 < 32 {
        ceil_mask |= 1u32 << sem5;
    }
    o.copy(0x24, vb, t + 4, 4)?;
    o.u32(0x28, dom_grp_mask)?;
    o.u32(0x2c, dom_grp_mask & !ceil_mask)?;
    o.u32(0x30, dom_grp_mask & ceil_mask)?;
    o.u32(0x34, limit_mask)?;
    o.u32(0x38, balance_mask)?;
    o.u8(0x4c, 0xff)?;
    o.u8(0x58, 1)?;
    o.u8(0x88, 0xff)?;

    // Sub-group 1 (`0x3ca0`, stride `0x30`): embedded `PWR_POLICY_RELATIONSHIP`
    // (`_nv053617rm`, `_nv053620rm`, `_nv015717rm`).
    let sub = 0xa0 + 32 * 0x1e0;
    let mut rel_mask = 0u32;
    let mut i = 0usize;
    while i < rel_n {
        if (emitted_rel_mask & (1u32 << i)) == 0 {
            i += 1;
            continue;
        }
        let ra = rel_base + i * rel_es;
        let rty = vb.b(ra)? & 0x0f;
        let pol_idx = vb.b(ra + 1)?;
        let re = sub + 0x10 + i * 0x30;
        match rty {
            0x01 => {
                // WEIGHT -> PMU type 0x00.
                rel_mask |= 1u32 << i;
                o.u8(re, 0x00)?;
                o.u8(re + 4, pol_idx)?;
                o.u16(re + 8, vb.u16(ra + 2)?)?;
            }
            0x02 if rel_es >= 10 => {
                // BALANCE -> PMU type 0x01 (`_nv013039rm`, `_nv015717rm`).
                let p0 = vb.u32(ra + 2)?;
                let p1 = vb.u32(ra + 6)?;
                let gpio_func = ((p0 >> 8) & 0xff) as u8;
                // `_nv051592rm`: DCB 4.1 `outHwEnum` -> `RM_PMU_PMGR_PWM_SOURCE_*`
                // (`0x59` = PMGR_FAN 1, `0x5c` = PMGR_PWM 2, `0x5e` = THERM_PWM 3).
                let pwm_src = vb
                    .dcb_gpio_lookup(gpio_func)
                    .and_then(|(g, ver)| {
                        if ver == 0x41 {
                            match g.output_hw_enum {
                                0x59 => Some(1u32),
                                0x5c => Some(2u32),
                                0x5e => Some(3u32),
                                _ => None,
                            }
                        } else {
                            None
                        }
                    })
                    .unwrap_or(2u32);
                let clk_hz = if pwm_src == 3 {
                    pmu_volt::UTILSCLK_HZ
                } else {
                    13_500_000u32 // XTAL / 2 (`_nv051649rm`)
                };
                let freq_hz = p1 & 0x00ff_ffff;
                let raw_period = clk_hz.checked_div(freq_hz).unwrap_or(0);
                let pct_ufxp16_16 = |pct: u8| -> u32 {
                    let c = if pct > 100 { 100u32 } else { u32::from(pct) };
                    ((c * 0x1_0000 + 50) / 100).min(0x1_0000)
                };
                let duty_init = pct_ufxp16_16(((p0 >> 16) & 0xff) as u8);
                let duty_step = pct_ufxp16_16(((p0 >> 24) & 0xff) as u8);
                let phase_est_ch = if rel_es >= 14 {
                    (vb.u32(ra + 10)? & 0xff) as u8
                } else {
                    1
                };
                rel_mask |= 1u32 << i;
                o.u8(re, 0x01)?;
                o.u8(re + 4, pol_idx)?;
                o.u32(re + 0x08, raw_period)?;
                o.u32(re + 0x0c, duty_init)?;
                o.u32(re + 0x10, duty_step)?;
                o.u32(re + 0x14, pwm_src)?;
                o.u8(re + 0x18, (p0 & 0xff) as u8)?; // secPolicyIdx
                o.u8(re + 0x19, ((p1 >> 24) & 0xff) as u8)?; // phaseCount
                o.u8(re + 0x1b, phase_est_ch)?;
            }
            _ => {}
        }
        i += 1;
    }
    o.u32(sub, 0x01 | 0xff << 8 | 0xff << 16)?;
    o.u16(sub + 4, pwr_device_slots(rel_mask))?;
    o.u32(sub + 8, rel_mask)?;

    // Sub-group 2 (`0x42b0`, stride `0x20`): embedded `PWR_VIOLATION` (`_nv053706rm`, `_nv015866rm`).
    let sub2 = sub + 0x10 + 32 * 0x30;
    let mut viol_mask = 0u32;
    if hs >= 0x24 {
        let viol_es = usize::from(vb.b(t + 0x22)?);
        let viol_n = usize::from(vb.b(t + 0x23)?);
        if viol_n > 32 || (viol_n > 0 && viol_es == 0) {
            return None;
        }
        let viol_base = rel_base.checked_add(rel_n.checked_mul(rel_es)?)?;
        if !vb.table_fits(viol_base, 0, viol_es, viol_n) {
            return None;
        }
        let mut i = 0usize;
        while i < viol_n {
            let va = viol_base + i * viol_es;
            let b0 = vb.b(va)?;
            if (b0 & 0x07) == 0x01 {
                if viol_es < 13 {
                    return None;
                }
                // PROPGAIN -> PMU type 0x00. Validate `(policyRelIdxFirst, policyRelIdxLast)`
                // against the final `emitted_rel_mask`: accept `(0xff, 0xff)` as unused, and
                // reject half-`0xff`, inverted, or unemitted/dropped relationship ranges.
                let rel_first = vb.b(va + 9)?;
                let rel_last = vb.b(va + 10)?;
                if (rel_first, rel_last) != (0xff, 0xff) {
                    validate_prop_limit_range(rel_first, rel_last, emitted_rel_mask)??;
                }
                viol_mask |= 1u32 << i;
                let ve = sub2 + 0x10 + i * 0x20;
                o.u8(ve, 0x00)?;
                o.u8(ve + 5, (b0 >> 3) & 1)?; // thrmIdxType
                o.u8(ve + 6, vb.b(va + 1)?)?; // thrmIdx
                o.u8(ve + 7, vb.b(va + 2)?)?; // sampleMult
                o.u16(ve + 8, vb.u16(va + 3)?)?; // violTarget
                o.u32(ve + 0x0c, vb.u32(va + 5)?)?; // propGain
                o.u8(ve + 0x10, rel_first)?; // policyRelIdxFirst
                o.u8(ve + 0x11, rel_last)?; // policyRelIdxLast
            }
            i += 1;
        }
    }
    o.u32(sub2, 0x01 | 0xff << 8 | 0xff << 16)?;
    o.u16(sub2 + 4, pwr_device_slots(viol_mask))?;
    o.u32(sub2 + 8, viol_mask)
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
/// (mask 0x83); 16 for mask 0x83ff on a PCIe board in #136, where the hard-coded 8 made the
/// PMU fault in the device walk and the derived count let the group SET return status 0.
pub fn pwr_device_slots(mask: u32) -> u16 {
    (32 - mask.leading_zeros()) as u16
}

/// What the copy-out region needs from the VBIOS: the emitted `PWR_CHANNEL` mask from the
/// Power Topology Table 2.0 (BIT `'P'` slot `0x3c`, `GROUPS[7]` class `0x28` `PWR_MONITOR`,
/// channels of type 1 SENSOR or 2 SUMMATION) and its `PWR_CHRELATIONSHIP` sub-group count.
/// `None` if the table is not understood.
pub fn pwr_device_status_shape(vb: &Vbios<'_>) -> Option<(u32, u16)> {
    let d = pwr_devices(vb)?;
    Some((d.mask, d.top))
}

/// Returns the emitted `PWR_CHANNEL` slot bitmask uploaded by `GROUPS[7]` (`class 0x28`,
/// BIT `'P'` slot `0x3c` Power Topology Table 2.0), or `None` if absent/malformed.
///
/// Separate from `GROUPS[6]` (`class 0x27`, BIT `'P'` slot `0x28` Power Sensors / `PWR_DEVICE`
/// table): `FAN_POLICY`'s `fanStopPwrTopologyIdx` indexes this `PWR_CHANNEL` topology set.
pub fn pwr_channel_mask(vb: &Vbios<'_>) -> Option<u32> {
    Some(pwr_devices(vb)?.mask)
}

/// Byte `i` of the copy-out region for a [`pwr_device_status_shape`]: header
/// `01 ff 28 00`, slots ([`pwr_device_slots`], as the SET group), mask; at 0xc10 (after 32 status
/// slots of 0x60) the sub-group header `01 ff ff 00`, count, mask 0; zero elsewhere.
pub fn copy_out_byte(mask: u32, count: u16, i: usize) -> u8 {
    const SUB: usize = 0x10 + 32 * 0x60;
    let m = mask.to_le_bytes();
    let c = count.to_le_bytes();
    match i {
        0 | SUB => 0x01,
        1 => 0xff,
        2 => COPY_OUT.class,
        4 => pwr_device_slots(mask) as u8,
        8..=11 => m[i - 8],
        _ if i == SUB + 1 || i == SUB + 2 => 0xff,
        _ if i == SUB + 4 || i == SUB + 5 => c[i - SUB - 4],
        _ => 0,
    }
}

// ------------------------------------------------ VFE_LOAD + DCB GPIO + VOLT (R580 [A])

/// `RM_PMU_UNIT_PERF` (`0x13`) / `RM_PMU_RPC_ID_PERF_VFE_LOAD` (`func = 2`, `_nv050805rm`).
pub const UNIT_PERF: u8 = 0x13;
pub const FUNC_VFE_LOAD: u8 = 0x02;
pub const RPC_SIZE_VFE_LOAD: usize = 0x14;

/// Builds a `RM_PMU_RPC_ID_PERF_VFE_LOAD` RPC (`_nv050805rm`, `unit=0x13`, `func=0x02`,
/// `0x14` bytes, `scratch_bytes=0`, `[0x10] = bLoad`).
pub fn build_vfe_load_rpc(load: bool) -> [u8; RPC_SIZE_VFE_LOAD] {
    let mut rpc = [0u8; RPC_SIZE_VFE_LOAD];
    rpc[1] = UNIT_PERF;
    rpc[2] = FUNC_VFE_LOAD;
    rpc[0x10] = u8::from(load);
    rpc
}

fn dcb_gpio_table_offset(vb: &Vbios<'_>) -> Option<usize> {
    let dcb = u32::from(vb.u16(0x36)?);
    if dcb == 0 {
        return None;
    }
    let mut hdr = [0u8; 60];
    let status = rom_dcb::parse_header(vb.rom, dcb, &mut hdr).ok()?;
    if status != NvStatus::OK || le::idx::u32(&hdr, 12) != 0x4edc_bdcb {
        return None;
    }
    let raw_gpio = le::idx::u32(&hdr, 16);
    if raw_gpio == 0 {
        return None;
    }
    vb.remap(raw_gpio)
}

fn for_each_dcb_gpio(
    vb: &Vbios<'_>,
    mut visit: impl FnMut(rom_dcb::DcbGpioEntry, u8),
) -> Option<()> {
    let t = dcb_gpio_table_offset(vb)?;
    let ver = vb.b(t)?;
    let hs = usize::from(vb.b(t + 1)?);
    let ecnt = usize::from(vb.b(t + 2)?);
    let esz = usize::from(vb.b(t + 3)?);
    if ecnt > 64 {
        return None;
    }
    let (min_hs, min_esz) = match ver {
        0x40 => (4usize, 4usize),
        0x41 => (6usize, 5usize),
        _ => return None,
    };
    if hs < min_hs || esz < min_esz {
        return None;
    }
    // Validate that the full declared table (`hs + ecnt * esz`) fits inside `vb.rom` before
    // yielding any entry, even when `esz` exceeds the bytes we decode (e.g. 7-byte DCB 4.1).
    if !vb.table_fits(t, hs, esz, ecnt) {
        return None;
    }
    let mut i = 0usize;
    while i < ecnt {
        let off = t + hs + i * esz;
        let entry = if ver == 0x40 {
            rom_dcb::DcbGpioEntry::decode_v40(vb.u32(off)?)
        } else {
            let word0 = vb.u32(off)?;
            let word1 = if esz >= 6 {
                vb.u16(off + 4)?
            } else {
                u16::from(vb.b(off + 4)?)
            };
            rom_dcb::DcbGpioEntry::decode_v41(word0, word1)
        };
        if let Some(entry) = entry {
            visit(entry, ver);
        }
        i += 1;
    }
    Some(())
}

/// Resolves a logical DCB GPIO function byte (`0xff` -> `0xff`) to its physical GPIO pin
/// number using the card's DCB 4.0/4.1 GPIO table.
pub fn dcb_gpio_lookup_pin(vb: &Vbios<'_>, func: u8) -> u8 {
    vb.dcb_gpio_lookup(func).map_or(0xff, |(e, _)| e.pin)
}

/// Populates a `RM_PMU_RPC_ID_PMGR_GPIO_INIT_CFG` (`0xd4` bytes, `_nv030067rm` / `_nv030071rm`)
/// RPC directly in `rpc` from the VBIOS DCB GPIO table, capped to GV100's 32 physical GPIO
/// pins (`_nv029906rm` `0x20`). Returns `false` if no valid DCB GPIO table is present.
#[inline(never)]
pub fn build_pmgr_gpio_init_cfg(
    vb: &Vbios<'_>,
    rpc: &mut [u8; pmu_pmgr::RPC_SIZE_PMGR_GPIO_INIT_CFG],
) -> bool {
    pmu_pmgr::begin_pmgr_gpio_init_cfg_rpc(rpc, pmu_pmgr::GV100_GPIO_PIN_COUNT);
    let max_pins = usize::from(pmu_pmgr::GV100_GPIO_PIN_COUNT);
    let ok = for_each_dcb_gpio(vb, |entry, _| {
        let p = usize::from(entry.pin);
        if p < max_pins {
            pmu_pmgr::merge_pmgr_gpio_pin_cfg(
                rpc,
                p,
                pmu_pmgr::PmuGpioPinCfg {
                    flags: entry.pmu_init_flags(),
                    input_hw_enum: entry.input_hw_enum,
                    output_hw_enum: entry.output_hw_enum,
                },
            );
        }
    })
    .is_some();
    if !ok {
        return false;
    }
    rpc[0x10] = pmu_pmgr::GV100_GPIO_PIN_COUNT;
    true
}

/// Parsed GV100 VBIOS `BIT 'P'` VOLT configuration (`+0x68` RAIL, `+0x6c` DEVICE, `+0x70` POLICY).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosVoltConfig {
    pub volt_domain_hal: u8,
    pub logic_rail_idx: u8,
    pub default_pwm_dev_idx: u8,
    pub raw_period: u32,
    pub volt_base_uv: i32,
    pub volt_offset_scale_uv: i32,
    pub volt_min_uv: u32,
    pub volt_max_uv: u32,
    pub boot_uv: u32,
    pub volt_step_uv: u32,
    pub perf_core_vf_seq_policy_idx: u8,
}

impl VbiosVoltConfig {
    /// Returns the device's configured PWM quantum in microvolts when calibrated (`!= 0`),
    /// falling back to [`pmu_volt::VOLT_STEP_UV`] only when no calibrated step is present.
    #[inline]
    pub const fn pwm_quantum_uv(&self) -> u32 {
        if self.volt_step_uv != 0 {
            self.volt_step_uv
        } else {
            pmu_volt::VOLT_STEP_UV
        }
    }
}

/// Parses the `VOLT_RAIL` v1.x (`ver & 0xf0 == 0x10`, `es >= 7`, `_nv000915rm` `0x2a5290`, used on
/// Tesla V100-PCIE `es = 12` and Quadro GV100 `es = 13`) or v2.x (`ver & 0xf0 == 0x20`,
/// `es >= 17`) table header at `BIT 'P'` `+0x68`.
/// Returns `(table_off, hs, es, count, volt_domain_hal, is_v1)`.
fn volt_rail_header(vb: &Vbios<'_>) -> Option<(usize, usize, usize, usize, u8, bool)> {
    let t = vb.table_nonzero(0x68)?;
    let ver = vb.b(t)?;
    let hs = usize::from(vb.b(t + 1)?);
    let es = usize::from(vb.b(t + 2)?);
    let n = usize::from(vb.b(t + 3)?);
    let is_v1 = (ver & 0xf0) == 0x10;
    let is_v2 = (ver & 0xf0) == 0x20;
    if (!is_v1 && !is_v2)
        || hs < 5
        || n == 0
        || n > 32
        || (is_v1 && es < 7)
        || (is_v2 && es < 17)
        || !vb.table_fits(t, hs, es, n)
    {
        return None;
    }
    let hal = match (is_v1, vb.b(t + 4)?) {
        (_, 0) => pmu_volt::VOLT_DOMAIN_HAL_SINGLE_RAIL,
        (true, 1) => pmu_volt::VOLT_DOMAIN_HAL_SPLIT_RAIL_V1X,
        (false, 1) => pmu_volt::VOLT_DOMAIN_HAL_SPLIT_RAIL,
        _ => return None,
    };
    Some((t, hs, es, n, hal, is_v1))
}

/// Parses the `VOLT_DEVICE` v1.x (`ver & 0xf0 == 0x10`, `_nv000275rm`) header at `BIT 'P'` `+0x6c`,
/// validating that the full declared table extent (`hs + n * es`) fits inside `vb.rom`.
fn volt_device_header(vb: &Vbios<'_>) -> Option<(usize, usize, usize, usize)> {
    let t = vb.table_nonzero(0x6c)?;
    if (vb.b(t)? & 0xf0) != 0x10 {
        return None;
    }
    let hs = usize::from(vb.b(t + 1)?);
    let es = usize::from(vb.b(t + 2)?);
    let n = usize::from(vb.b(t + 3)?);
    if hs < 4 || es < 24 || n == 0 || n > 32 || !vb.table_fits(t, hs, es, n) {
        return None;
    }
    Some((t, hs, es, n))
}

/// Parses the `VOLT_POLICY` v1.x/v2.x (`_nv000276rm`) header at `BIT 'P'` `+0x70`,
/// validating that the full declared table extent (`hs + n * es`) fits inside `vb.rom`.
fn volt_policy_header(vb: &Vbios<'_>) -> Option<(usize, usize, usize, usize, bool, u8)> {
    let t = vb.table_nonzero(0x70)?;
    let ver = vb.b(t)?;
    let hs = usize::from(vb.b(t + 1)?);
    let es = usize::from(vb.b(t + 2)?);
    let n = usize::from(vb.b(t + 3)?);
    let is_v1 = (ver & 0xf0) == 0x10;
    let is_v2 = (ver & 0xf0) == 0x20;
    if (!is_v1 && !is_v2)
        || hs < 4
        || n == 0
        || n > 32
        || (is_v1 && es < 9)
        || (is_v2 && es < 5)
        || !vb.table_fits(t, hs, es, n)
    {
        return None;
    }
    let perf_idx = if is_v1 && hs >= 5 { vb.b(t + 4)? } else { 0 };
    Some((t, hs, es, n, is_v1, perf_idx))
}

fn parse_volt_device_at(
    vb: &Vbios<'_>,
    v: usize,
    es: usize,
    hal: u8,
    hw_pwm0: u32,
) -> Option<pmu_volt::VoltDevicePwmParams> {
    if !vb.table_fits(v, 0, es, 1) || vb.b(v)? != 0x02 {
        return None;
    }
    let domain_idx = vb.b(v + 1)?;
    let volt_domain = pmu_volt::volt_domain_from_idx(hal, domain_idx);
    if volt_domain == 0 {
        return None;
    }
    let switch_delay_us = u32::from(vb.u16(v + 2)?);
    if switch_delay_us == 0 {
        return None;
    }
    let param0 = vb.u32(v + 4)?;
    let param1 = vb.u32(v + 8)?;
    let param2 = vb.u32(v + 12)?;
    let param3 = vb.u32(v + 16)?;
    let param4 = vb.u32(v + 20)?;

    let pwm_freq_hz = param0 & 0x00ff_ffff;
    let min_uv = param1 & 0x00ff_ffff;
    // `_nv000275rm` (`2a948c`): rejects `param1 > 0x03ff_ffff` (raw_op > 3).
    let raw_op = (param1 >> 24) as u8;
    if raw_op > 3 {
        return None;
    }
    let op_type = raw_op + 1;
    let max_uv = param2 & 0x00ff_ffff;
    if min_uv == 0 || max_uv == 0 || min_uv > max_uv {
        return None;
    }
    let b_hi_offset = if op_type == pmu_volt::VOLT_DEV_OP_DEFAULT {
        ((param2 >> 24) & 1) as u8
    } else {
        0
    };
    let volt_base_uv = pmu_volt::decode_signed_22_24(param3);
    let volt_offset_scale_uv = pmu_volt::decode_signed_22_24(param4);
    if volt_offset_scale_uv == 0 {
        return None;
    }
    // `_nv000275rm` (`2a93b8`, `2a999e`): reads `param5` only when `es >= 32` (`> 0x1f`);
    // otherwise uses `gpio_pin = 0xff` and `hi_offset = 0xffff_ffff`.
    let (gpio_pin, hi_offset) = if es >= 32 {
        let param5 = vb.u32(v + 24)?;
        let func = (param5 & 0xff) as u8;
        (dcb_gpio_lookup_pin(vb, func), param5 >> 8)
    } else {
        (0xff, 0xffff_ffff)
    };
    let raw_period = pmu_volt::pwm_raw_period_from_freq_hz(pwm_freq_hz, hw_pwm0);
    let volt_step_uv = pmu_volt::pwm_step_uv(volt_offset_scale_uv, raw_period);
    let source = pmu_volt::pwm_source_for_op(op_type, volt_domain)?;
    let (source_hi, source_hi2) = if b_hi_offset != 0 {
        (u32::from(source) + 0x18, u32::from(source) + 0x1e)
    } else {
        (0, 0)
    };
    Some(pmu_volt::VoltDevicePwmParams {
        switch_delay_us,
        min_uv,
        max_uv,
        volt_step_uv,
        raw_period,
        volt_base_uv,
        volt_offset_scale_uv,
        source,
        gpio_pin,
        hi_offset,
        source_hi,
        b_hi_offset,
        source_hi2,
    })
}

/// Registers emitted `VOLT_DEVICE` entries onto a `VOLT_RAIL` matching R580 `_nv016645rm`
/// (`voltRailVoltDevRegister` `[A]`):
/// - `op == 1` (`DEFAULT`): sets `volt_dev_idx_default` (`+0x11`) and bit in `volt_dev_mask` (`+0x18`)
/// - `op == 4` (`DEFAULT_THERM`): sets `volt_dev_idx_ipc_vmin` (`+0x12`)
/// - `op == 2` (`LPWR_SLEEP_STATE`): sets bit in `volt_dev_mask` (`+0x18`)
/// - `op == 3` (`IPC_VMIN`): does not modify `volt_dev_mask`
fn volt_rail_dev_registration(
    vb: &Vbios<'_>,
    hal: u8,
    domain: u8,
    dev_mask_filter: u32,
) -> Option<(u8, u8, u32)> {
    let (d_off, dhs, des, dn) = volt_device_header(vb)?;
    let mut dev_idx_default = 0xffu8;
    let mut dev_idx_ipc_vmin = 0xffu8;
    let mut volt_dev_mask = 0u32;
    let mut d = 0usize;
    while d < dn {
        if (dev_mask_filter & (1u32 << d)) != 0 {
            let dv = d_off.checked_add(dhs)?.checked_add(d.checked_mul(des)?)?;
            if vb.b(dv)? == 0x02 {
                let d_dom = pmu_volt::volt_domain_from_idx(hal, vb.b(dv + 1)?);
                if d_dom == domain {
                    let raw_op = (vb.u32(dv + 8)? >> 24) as u8;
                    if raw_op <= 3 {
                        let op = raw_op + 1;
                        match op {
                            pmu_volt::VOLT_DEV_OP_DEFAULT => {
                                if dev_idx_default == 0xff {
                                    dev_idx_default = d as u8;
                                }
                                volt_dev_mask |= 1u32 << d;
                            }
                            pmu_volt::VOLT_DEV_OP_DEFAULT_THERM => {
                                if dev_idx_ipc_vmin == 0xff {
                                    dev_idx_ipc_vmin = d as u8;
                                }
                            }
                            pmu_volt::VOLT_DEV_OP_LPWR_SLEEP_STATE => {
                                volt_dev_mask |= 1u32 << d;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        d += 1;
    }
    Some((dev_idx_default, dev_idx_ipc_vmin, volt_dev_mask))
}

/// Parses the primary GV100 LOGIC rail and default PWM device configuration from VBIOS
/// `BIT 'P'` `+0x68/+0x6c/+0x70` (`_nv000915rm` / `_nv000275rm` / `_nv000276rm`).
pub fn parse_volt_config(vb: &Vbios<'_>, hw_pwm0: u32) -> Option<VbiosVoltConfig> {
    let (rt, rhs, res, rn, hal, _) = volt_rail_header(vb)?;
    let (dt, dhs, des, dn) = volt_device_header(vb)?;
    let mut logic_rail_idx = None;
    let mut boot_uv = 0u32;
    let mut i = 0usize;
    while i < rn {
        let rv = rt.checked_add(rhs)?.checked_add(i.checked_mul(res)?)?;
        vb.b(rv.checked_add(res - 1)?)?;
        if pmu_volt::volt_domain_from_idx(hal, i as u8) == pmu_volt::VOLT_DOMAIN_LOGIC {
            boot_uv = vb.u32(rv)?;
            logic_rail_idx = Some(i as u8);
            break;
        }
        i += 1;
    }
    let logic_rail_idx = logic_rail_idx?;
    // Filter to device slots that actually parse via `parse_volt_device_at` (matching
    // `emit_volt_device` / `emit_volt_rail`) so a malformed slot 0 does not mask a valid slot 1.
    let mut valid_dev_mask = 0u32;
    let mut d = 0usize;
    while d < dn && d < 32 {
        let dv = dt.checked_add(dhs)?.checked_add(d.checked_mul(des)?)?;
        if parse_volt_device_at(vb, dv, des, hal, hw_pwm0).is_some() {
            valid_dev_mask |= 1u32 << d;
        }
        d += 1;
    }
    let (default_dev_idx, _, _) =
        volt_rail_dev_registration(vb, hal, pmu_volt::VOLT_DOMAIN_LOGIC, valid_dev_mask)?;
    if usize::from(default_dev_idx) >= dn {
        return None;
    }
    let dv = dt
        .checked_add(dhs)?
        .checked_add(usize::from(default_dev_idx).checked_mul(des)?)?;
    let dev = parse_volt_device_at(vb, dv, des, hal, hw_pwm0)?;

    let perf_core_vf_seq_policy_idx =
        volt_policy_header(vb).map_or(0, |(_, _, _, _, _, perf_idx)| perf_idx);

    Some(VbiosVoltConfig {
        volt_domain_hal: hal,
        logic_rail_idx,
        default_pwm_dev_idx: default_dev_idx,
        raw_period: dev.raw_period,
        volt_base_uv: dev.volt_base_uv,
        volt_offset_scale_uv: dev.volt_offset_scale_uv,
        volt_min_uv: dev.min_uv,
        volt_max_uv: dev.max_uv,
        boot_uv,
        volt_step_uv: dev.volt_step_uv,
        perf_core_vf_seq_policy_idx,
    })
}

/// Emits the GV100 `VOLT_DEVICE` (`0x13`, `0x1e4b50`, `0x810` B) super-surface group from
/// VBIOS `BIT 'P'` `+0x6c`. Caller zero-fills the full `0x810`-byte region first.
/// Returns the active object bitmask (`!= 0`) on success.
pub fn emit_volt_device<S: FnMut(u32, u8)>(
    vb: &Vbios<'_>,
    hw_pwm0: u32,
    sink: &mut S,
) -> Option<u32> {
    let (_, _, _, _, hal, _) = volt_rail_header(vb)?;
    let (t, hs, es, n) = volt_device_header(vb)?;
    let mut o = Out {
        sink,
        len: pmu_volt::SS_SIZE_VOLT_DEVICE_SET,
    };
    let mut mask = 0u32;
    let mut ent = [0u8; pmu_volt::VOLT_DEVICE_ENTRY_BYTES];
    let mut i = 0usize;
    while i < n {
        let v = t.checked_add(hs)?.checked_add(i.checked_mul(es)?)?;
        if let Some(params) = parse_volt_device_at(vb, v, es, hal, hw_pwm0) {
            pmu_volt::write_volt_device_pwm_entry_params(&mut ent, &params);
            o.slice(
                pmu_volt::VOLT_DEVICE_HDR_BYTES + i * pmu_volt::VOLT_DEVICE_ENTRY_BYTES,
                &ent,
            )?;
            mask |= 1u32 << i;
        }
        i += 1;
    }
    if mask == 0 {
        return None;
    }
    let mut hdr = [0u8; pmu_volt::VOLT_DEVICE_HDR_BYTES];
    pmu_volt::write_volt_device_grp_hdr(&mut hdr, mask);
    o.slice(0, &hdr)?;
    Some(mask)
}

/// Emits the GV100 `VOLT_RAIL` (`0x12`, `0x1e5770`, `0xa20` B) super-surface group from
/// VBIOS `BIT 'P'` `+0x68` (`_nv000915rm` v1x / v2x -> `VOLT_RAIL_3X` type `0x02`).
/// Caller zero-fills the full `0xa20`-byte region first.
pub fn emit_volt_rail<S: FnMut(u32, u8)>(
    vb: &Vbios<'_>,
    emitted_dev_mask: u32,
    sink: &mut S,
) -> Option<u32> {
    let (t, hs, es, n, hal, is_v1) = volt_rail_header(vb)?;
    let mut o = Out {
        sink,
        len: pmu_volt::SS_SIZE_VOLT_RAIL_SET,
    };
    let mut mask = 0u32;
    let mut ent = [0u8; pmu_volt::VOLT_RAIL_ENTRY_BYTES];
    let mut i = 0usize;
    while i < n {
        let v = t.checked_add(hs)?.checked_add(i.checked_mul(es)?)?;
        vb.b(v.checked_add(es - 1)?)?;
        let domain = pmu_volt::volt_domain_from_idx(hal, i as u8);
        if domain == 0 {
            i += 1;
            continue;
        }
        let (dev_idx_dft, dev_idx_ipc_vmin, volt_dev_mask) =
            volt_rail_dev_registration(vb, hal, domain, emitted_dev_mask)?;
        // Skip rails with no emitted DEFAULT device (PMU `VOLT_LOAD` `0x24d34` requires a valid
        // `voltDevIdxDefault` at `+0x11`).
        if dev_idx_dft == 0xff {
            i += 1;
            continue;
        }
        let expand_vfe = |lo: u8| if lo == 0xff { 0xffffu16 } else { u16::from(lo) };
        let boot_uv = vb.u32(v)?;
        let leakage_pwr = if is_v1 {
            if es >= 8 {
                vb.b(v + 0x07)?
            } else {
                0xff
            }
        } else {
            vb.b(v + 0x09)?
        };
        let (
            rel_limit,
            alt_rel_limit,
            ov_limit,
            volt_margin,
            boot_volt_vfe,
            dyn_pwr,
            clk_domains_prog_mask,
            adc_dev_mask,
            adc_vfe0,
            adc_vfe1,
            ba_vmin_dev_idx,
        ) = if is_v1 {
            // Exact `_nv000915rm` v1x progressive field ladder (`es >= 7`, `0x2a53f0..0x2a57a5`):
            // `+0x04..+0x06` always present; `+0x07` (`es >= 8`), `+0x09` (`es >= 10`),
            // `+0x0a` (`es >= 11`), `+0x0b` (`es >= 12`, Tesla V100-PCIE), `+0x0d` (`es >= 14`).
            let volt_margin = if es >= 10 {
                expand_vfe(vb.b(v + 0x09)?)
            } else {
                0xffff
            };
            let boot_volt_vfe = if es >= 11 {
                expand_vfe(vb.b(v + 0x0a)?)
            } else {
                0xffff
            };
            let dyn_pwr = if es >= 12 { vb.b(v + 0x0b)? } else { 0xff };
            let clk_mask = if es >= 14 {
                let idx = vb.b(v + 0x0d)?;
                if idx < 32 {
                    1u32 << idx
                } else {
                    0
                }
            } else {
                0
            };
            (
                expand_vfe(vb.b(v + 0x04)?),
                expand_vfe(vb.b(v + 0x05)?),
                expand_vfe(vb.b(v + 0x06)?),
                volt_margin,
                boot_volt_vfe,
                dyn_pwr,
                clk_mask,
                0u8,
                0xffffu16,
                0xffffu16,
                0xffu8,
            )
        } else {
            // Exact `_nv000915rm` v2x layout (`es >= 17`).
            let vfe_u16 = |lo_off: usize, hi_off: usize| -> Option<u16> {
                let lo = vb.b(v + lo_off)?;
                if es > hi_off {
                    let hi = vb.b(v + hi_off)?;
                    Some(u16::from(lo) | (u16::from(hi) << 8))
                } else {
                    Some(expand_vfe(lo))
                }
            };
            let (adc_mask, vfe0, vfe1) = if es >= 20 {
                (vb.b(v + 0x11)?, vfe_u16(0x12, 0x1d)?, vfe_u16(0x13, 0x1e)?)
            } else {
                (0, 0xffff, 0xffff)
            };
            let raw_ba_vmin = if es >= 23 { vb.b(v + 0x14)? } else { 0xff };
            let ba_vmin = if usize::from(raw_ba_vmin) < 32
                && (emitted_dev_mask & (1u32 << raw_ba_vmin)) != 0
            {
                raw_ba_vmin
            } else {
                0xff
            };
            (
                vfe_u16(0x04, 0x17)?,
                vfe_u16(0x05, 0x18)?,
                vfe_u16(0x06, 0x19)?,
                vfe_u16(0x07, 0x1a)?,
                vfe_u16(0x08, 0x1b)?,
                vb.b(v + 0x0a)?,
                vb.u32(v + 0x0d)?,
                adc_mask,
                vfe0,
                vfe1,
                ba_vmin,
            )
        };

        let params = pmu_volt::VoltRail3xParams {
            rel_limit_vfe_idx: rel_limit,
            alt_rel_limit_vfe_idx: alt_rel_limit,
            ov_limit_vfe_idx: ov_limit,
            volt_margin_limit_vfe_idx: volt_margin,
            boot_volt_vfe_idx: boot_volt_vfe,
            leakage_pwr_equ_idx: leakage_pwr,
            volt_dev_idx_default: dev_idx_dft,
            volt_dev_idx_ipc_vmin: dev_idx_ipc_vmin,
            dynamic_pwr_equ_idx: dyn_pwr,
            clk_domains_prog_mask,
            volt_dev_mask,
            volt_dev_mask_sleep: 0,
            vbios_boot_uv: boot_uv,
            ba_vmin_volt_dev_idx: ba_vmin_dev_idx,
            volt_domain: domain,
            adc_dev_mask,
            adc_vfe_idx0: adc_vfe0,
            adc_vfe_idx1: adc_vfe1,
        };
        pmu_volt::write_volt_rail_3x_entry(&mut ent, &params);
        o.slice(
            pmu_volt::VOLT_RAIL_HDR_BYTES + i * pmu_volt::VOLT_RAIL_ENTRY_BYTES,
            &ent,
        )?;
        mask |= 1u32 << i;
        i += 1;
    }
    if mask == 0 {
        return None;
    }
    let mut hdr = [0u8; pmu_volt::VOLT_RAIL_HDR_BYTES];
    pmu_volt::write_volt_rail_grp_hdr(&mut hdr, mask, hal);
    o.slice(0, &hdr)?;
    Some(mask)
}

/// Emits the GV100 `VOLT_POLICY` (`0x14`, `0x1e5360`, `0x410` B) super-surface group from
/// VBIOS `BIT 'P'` `+0x70` (`_nv000276rm` v1x/v2x), validating every rail reference against
/// `emitted_rail_mask` and `perfCoreVFSeqPolicyIdx` against the emitted policy mask.
/// Caller zero-fills the full `0x410` B first.
pub fn emit_volt_policy<S: FnMut(u32, u8)>(
    vb: &Vbios<'_>,
    emitted_rail_mask: u32,
    sink: &mut S,
) -> Option<u32> {
    let (t, hs, es, n, is_v1, perf_idx) = volt_policy_header(vb)?;
    let mut o = Out {
        sink,
        len: pmu_volt::SS_SIZE_VOLT_POLICY_SET,
    };
    let mut mask = 0u32;
    let mut ent = [0u8; pmu_volt::VOLT_POLICY_ENTRY_BYTES];
    let expand_vfe = |b: u8| if b == 0xff { 0xffffu16 } else { u16::from(b) };
    let has_rail = |r: u8| usize::from(r) < 32 && (emitted_rail_mask & (1u32 << r)) != 0;
    let mut i = 0usize;
    while i < n {
        let v = t.checked_add(hs)?.checked_add(i.checked_mul(es)?)?;
        let raw_ty = vb.b(v)?;
        let policy_type = if is_v1 {
            if !(1..=5).contains(&raw_ty) {
                i += 1;
                continue;
            }
            raw_ty
        } else {
            // `_nv000276rm` `.rodata+0x4c4c250 = [0x07, 0x05, 0x08, 0x01]` `[D]`.
            match raw_ty {
                0 => pmu_volt::VOLT_POLICY_TYPE_MULTI_RAIL_SINGLE_STEP,
                1 => pmu_volt::VOLT_POLICY_TYPE_MULTI_RAIL,
                2 => pmu_volt::VOLT_POLICY_TYPE_MULTI_RAIL_MULTI_STEP,
                3 => pmu_volt::VOLT_POLICY_TYPE_SINGLE_RAIL,
                _ => {
                    i += 1;
                    continue;
                }
            }
        };
        let param0 = vb.u32(v + 1)?;
        let params = match policy_type {
            pmu_volt::VOLT_POLICY_TYPE_SINGLE_RAIL => {
                let rail_idx = (param0 & 0xff) as u8;
                if !has_rail(rail_idx) {
                    i += 1;
                    continue;
                }
                pmu_volt::VoltPolicyParams::single_rail(rail_idx)
            }
            pmu_volt::VOLT_POLICY_TYPE_SINGLE_RAIL_MULTI_STEP => {
                let rail_idx = (param0 & 0xff) as u8;
                if !has_rail(rail_idx) {
                    i += 1;
                    continue;
                }
                let inter_switch_delay_us = if is_v1 && es >= 9 {
                    (vb.u32(v + 5)? & 0xffff) as u16
                } else {
                    0
                };
                let (ramp_up_step_uv, ramp_down_step_uv) = if is_v1 && es >= 17 {
                    (vb.u32(v + 9)?, vb.u32(v + 13)?)
                } else {
                    (0, 0)
                };
                pmu_volt::VoltPolicyParams {
                    policy_type,
                    rail_idx_or_mask: u32::from(rail_idx),
                    rail_idx_slave: 0xff,
                    delta_min_vfe_idx: 0xffff,
                    delta_max_vfe_idx: 0xffff,
                    inter_switch_delay_us,
                    ramp_up_step_uv,
                    ramp_down_step_uv,
                }
            }
            pmu_volt::VOLT_POLICY_TYPE_SPLIT_RAIL_MULTI_STEP
            | pmu_volt::VOLT_POLICY_TYPE_SPLIT_RAIL_SINGLE_STEP => {
                let master = (param0 & 0xff) as u8;
                let slave = ((param0 >> 8) & 0xff) as u8;
                if !has_rail(master) || !has_rail(slave) {
                    i += 1;
                    continue;
                }
                let inter_switch_delay_us = if policy_type
                    == pmu_volt::VOLT_POLICY_TYPE_SPLIT_RAIL_MULTI_STEP
                    && is_v1
                    && es >= 9
                {
                    (vb.u32(v + 5)? & 0xffff) as u16
                } else {
                    0
                };
                let (dmin, dmax) = if is_v1 && es >= 19 {
                    let hi = vb.u16(v + 17)?;
                    (
                        u16::from(((param0 >> 16) & 0xff) as u8) | ((hi & 0xff) << 8),
                        u16::from(((param0 >> 24) & 0xff) as u8) | (hi & 0xff00),
                    )
                } else {
                    (
                        expand_vfe(((param0 >> 16) & 0xff) as u8),
                        expand_vfe(((param0 >> 24) & 0xff) as u8),
                    )
                };
                pmu_volt::VoltPolicyParams {
                    policy_type,
                    rail_idx_or_mask: u32::from(master),
                    rail_idx_slave: slave,
                    delta_min_vfe_idx: dmin,
                    delta_max_vfe_idx: dmax,
                    inter_switch_delay_us,
                    ramp_up_step_uv: 0,
                    ramp_down_step_uv: 0,
                }
            }
            _ => {
                if param0 == 0 || (param0 & !emitted_rail_mask) != 0 {
                    i += 1;
                    continue;
                }
                pmu_volt::VoltPolicyParams {
                    policy_type,
                    rail_idx_or_mask: param0,
                    rail_idx_slave: 0xff,
                    delta_min_vfe_idx: 0xffff,
                    delta_max_vfe_idx: 0xffff,
                    inter_switch_delay_us: 0,
                    ramp_up_step_uv: 0,
                    ramp_down_step_uv: 0,
                }
            }
        };
        pmu_volt::write_volt_policy_entry(&mut ent, &params);
        o.slice(
            pmu_volt::VOLT_POLICY_HDR_BYTES + i * pmu_volt::VOLT_POLICY_ENTRY_BYTES,
            &ent,
        )?;
        mask |= 1u32 << i;
        i += 1;
    }
    if mask == 0 || usize::from(perf_idx) >= 32 || (mask & (1u32 << perf_idx)) == 0 {
        return None;
    }
    let mut hdr = [0u8; pmu_volt::VOLT_POLICY_HDR_BYTES];
    pmu_volt::write_volt_policy_grp_hdr(&mut hdr, mask, perf_idx);
    o.slice(0, &hdr)?;
    Some(mask)
}

/// Returns the on-die GPU thermal sensor provider index (`0..=9`) for `THERM_CHANNEL[0]`
/// from BIT 'P' slot `0x48` (`THERM_CHANNEL` table v1.0, entry 0), falling back to `0`
/// (`TSENSE`) if the table is absent or entry 0 does not reference `THERM_DEVICE[0]`.
pub fn therm_channel0_gpu_provider(vb: &Vbios<'_>) -> u8 {
    let Some(t) = vb.table_nonzero(0x48) else {
        return 0;
    };
    let (Some(ver), Some(hs), Some(es), Some(n)) = (
        vb.b(t),
        vb.b(t + 1).map(usize::from),
        vb.b(t + 2).map(usize::from),
        vb.b(t + 3).map(usize::from),
    ) else {
        return 0;
    };
    if ver != 0x10 || hs < 4 || es < 5 || n == 0 || !vb.table_fits(t, hs, es, n) {
        return 0;
    }
    let e0 = t + hs;
    match (vb.b(e0), vb.b(e0 + 1), vb.b(e0 + 2)) {
        (Some(pmu_volt::THERM_CHANNEL_TYPE_DEVICE), Some(0), Some(prov))
            if prov <= pmu_volt::THERM_GPU_PROV_MAX =>
        {
            prov
        }
        _ => 0,
    }
}

#[cfg(test)]
#[path = "gv100_pmu_tables_tests.rs"]
mod tests;
