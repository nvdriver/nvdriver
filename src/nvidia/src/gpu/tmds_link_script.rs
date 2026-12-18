//! Per-link TMDS drive settings from the VBIOS display scripting table (GP10x).
//!
//! The BIT `'U'` token points at the display scripting table: a 5-byte header (version
//! `0x22`, header size, entry size 2, entry count) and 16-bit pointers to one record per
//! output link. A record starts with the DCB output type (2 = TMDS, 6 = DP), a zero byte, the
//! link key (`0x40` sublink A / `0x80` sublink B, OR'd with the DCB OR mask of the pad link)
//! and, at byte 5, the number of 6-byte entries that start at byte 12. An entry with the
//! condition byte `0xff` is unconditional; bytes 2-3 point at its enable list of
//! `{u16 pixel clock in 10 kHz, u16 script}` pairs, highest clock first, ending with clock 0.
//! The first pair whose clock the mode reaches selects the script.
//!
//! On a GTX 1060 (GP106) the HDMI link (key `0x82`) has four bands, split at 65, 165 and
//! 340 MHz. Each band script writes the pad drive (`0x61c118`), pre-emphasis (`0x61c120`),
//! the band byte of `0x61c144`, the link PLL control `0x61c00c` and the link control word
//! `0x61c018`. With the stock driver loaded, read-only readbacks of the HDMI SOR matched the
//! band values at pixel clocks from 25.175 to 241.5 MHz, on both sides of 65 and 165 MHz.
//!
//! Script opcodes walked here (lengths from the table data; the walk stops a script at
//! any other opcode and keeps what it recorded so far, while an instruction that runs past
//! the image end fails the whole read):
//! `0x5b u16` call, `0x58 addr u8 n n*u32` register sequence, `0x7a addr u32` write,
//! `0x6e addr mask val` read-modify-write (`(old & mask) | val`), `0x74 u16` delay,
//! `0x71` end. Address bits 31:24 `0x40` are SOR-relative (`+ sor * 0x800`); `0x60` also
//! adds the sublink (`+ sublink * 0x80`).

use crate::rmapi::nvml_ctrl::{prom_bit_header, prom_bit_token_pointer, prom_u8};

/// DCB output type of a TMDS link record.
pub const OUTPUT_TYPE_TMDS: u8 = 2;
/// Display scripting table version this parser knows.
const TABLE_VERSION: u8 = 0x22;
/// BIT token `'U'`.
const TOKEN_DISPLAY: u8 = 0x55;
/// Scripts live in the 64 KiB image the 16-bit pointers address.
const IMAGE_BYTES: u32 = 0x1_0000;
/// SOR register block of SOR 0 (`0x61c000 + sor * 0x800`).
const SOR_BASE: u32 = 0x0061_c000;
const SOR_STRIDE: u32 = 0x800;
const SUBLINK_STRIDE: u32 = 0x80;
const MAX_CALL_DEPTH: u32 = 4;
const MAX_OPS: u32 = 256;
const MAX_BANDS: u32 = 16;

/// Band-dependent SOR settings for one TMDS link at one pixel clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TmdsLinkDrive {
    /// Four lane drive bytes, `0x61c118 + sublink * 0x80`.
    pub drive: u32,
    /// Fifth drive byte, `0x61c11c + sublink * 0x80`, when the script writes it.
    pub drive_lane4: Option<u32>,
    /// Lane pre-emphasis bytes, `0x61c120 + sublink * 0x80`.
    pub preemphasis: u32,
    /// Bits 31:24 of `0x61c144` (and `0x61c1c4`).
    pub pad_band: u8,
    /// Link control, `0x61c018`.
    pub link_ctl: u32,
    /// Link PLL control, `0x61c00c`, when the script writes it.
    pub link_pll: Option<u32>,
}

/// Link key of a record: `0x40` (sublink A) or `0x80` (sublink B) with the DCB OR mask.
pub const fn tmds_link_key(or_mask: u8, sublink_b: bool) -> u8 {
    (if sublink_b { 0x80 } else { 0x40 }) | (or_mask & 0x3f)
}

/// One tracked SOR register: value and the mask of bits the script has set.
#[derive(Clone, Copy)]
struct Tracked {
    rel: u32,
    val: u32,
    known: u32,
}

impl Tracked {
    const fn new(rel: u32) -> Self {
        Self {
            rel,
            val: 0,
            known: 0,
        }
    }

    fn rmw(&mut self, mask: u32, val: u32) {
        self.val = (self.val & mask) | val;
        self.known |= !mask;
    }

    fn full(&self) -> Option<u32> {
        (self.known == u32::MAX).then_some(self.val)
    }
}

const DRIVE: usize = 0;
const LANE4: usize = 1;
const PRE: usize = 2;
const BAND: usize = 3;
const LINK_CTL: usize = 4;
const LINK_PLL: usize = 5;

fn rd_u16(rd: &mut impl FnMut(u32) -> u8, off: u32) -> u32 {
    u32::from(rd(off)) | (u32::from(rd(off + 1)) << 8)
}

fn rd_u32(rd: &mut impl FnMut(u32) -> u8, off: u32) -> u32 {
    rd_u16(rd, off) | (rd_u16(rd, off + 2) << 16)
}

struct Walk<R: FnMut(u32) -> u8> {
    rd: R,
    sublink: u32,
    regs: [Tracked; 6],
    ops: u32,
    /// An instruction ran past the image end.
    truncated: bool,
}

impl<R: FnMut(u32) -> u8> Walk<R> {
    fn u16(&mut self, off: u32) -> u32 {
        rd_u16(&mut self.rd, off)
    }

    fn u32(&mut self, off: u32) -> u32 {
        rd_u32(&mut self.rd, off)
    }

    /// SOR-relative offset of a script address, or `None` for any other address.
    fn sor_rel(&self, addr: u32) -> Option<u32> {
        let flags = addr >> 24;
        let reg = addr & 0x00ff_ffff;
        if flags & 0x40 == 0 || !(SOR_BASE..SOR_BASE + SOR_STRIDE).contains(&reg) {
            return None;
        }
        let link = if flags & 0x20 != 0 {
            self.sublink * SUBLINK_STRIDE
        } else {
            0
        };
        Some(reg - SOR_BASE + link)
    }

    fn record(&mut self, addr: u32, mask: u32, val: u32) {
        if let Some(rel) = self.sor_rel(addr) {
            for r in self.regs.iter_mut() {
                if r.rel == rel {
                    r.rmw(mask, val);
                }
            }
        }
    }

    /// `true` when the `len` bytes at `p` lie in the image; otherwise marks the walk
    /// truncated. `p` is below [`IMAGE_BYTES`] and `len` at most `6 + 4 * 255`, so the sum
    /// cannot overflow.
    fn fits(&mut self, p: u32, len: u32) -> bool {
        let ok = p + len <= IMAGE_BYTES;
        self.truncated |= !ok;
        ok
    }

    /// Walks the script at `p`; stops at `0x71`, an opcode it does not know, the image end,
    /// or the operation budget. An instruction whose operands do not fit in the image stops
    /// the walk as truncated.
    fn script(&mut self, mut p: u32, depth: u32) {
        while p < IMAGE_BYTES && self.ops < MAX_OPS && !self.truncated {
            self.ops += 1;
            match (self.rd)(p) {
                0x5b => {
                    if !self.fits(p, 3) {
                        return;
                    }
                    let target = self.u16(p + 1);
                    if depth < MAX_CALL_DEPTH {
                        self.script(target, depth + 1);
                    }
                    p += 3;
                }
                0x58 => {
                    if !self.fits(p, 6) {
                        return;
                    }
                    let addr = self.u32(p + 1);
                    let n = u32::from((self.rd)(p + 5));
                    if !self.fits(p, 6 + 4 * n) {
                        return;
                    }
                    for k in 0..n {
                        let v = self.u32(p + 6 + 4 * k);
                        // An address past `u32::MAX` is no SOR register.
                        if let Some(a) = addr.checked_add(4 * k) {
                            self.record(a, 0, v);
                        }
                    }
                    p += 6 + 4 * n;
                }
                0x7a => {
                    if !self.fits(p, 9) {
                        return;
                    }
                    let (addr, v) = (self.u32(p + 1), self.u32(p + 5));
                    self.record(addr, 0, v);
                    p += 9;
                }
                0x6e => {
                    if !self.fits(p, 13) {
                        return;
                    }
                    let (addr, mask, v) = (self.u32(p + 1), self.u32(p + 5), self.u32(p + 9));
                    self.record(addr, mask, v);
                    p += 13;
                }
                0x74 => {
                    if !self.fits(p, 3) {
                        return;
                    }
                    p += 3;
                }
                _ => return,
            }
        }
    }
}

/// Script offset of the band of `pclk_khz` in the enable list of the unconditional entry
/// of link record `rec`.
fn band_script(rd: &mut impl FnMut(u32) -> u8, rec: u32, pclk_khz: u32) -> Option<u32> {
    let entries = u32::from(rd(rec + 5));
    let mut e = rec + 12;
    for _ in 0..entries {
        if rd(e) == 0xff {
            let mut list = rd_u16(rd, e + 2);
            let pclk_10khz = pclk_khz / 10;
            for _ in 0..MAX_BANDS {
                if list + 4 > IMAGE_BYTES {
                    return None;
                }
                let (min, script) = (rd_u16(rd, list), rd_u16(rd, list + 2));
                if pclk_10khz >= min {
                    return (script != 0).then_some(script);
                }
                list += 4;
            }
            return None;
        }
        e += 6;
    }
    None
}

/// Drive settings the VBIOS script of TMDS link `key` (see [`tmds_link_key`]) programs at
/// `pclk_khz`, read from the PROM through `rd32(BAR0 address)`. `None` when the VBIOS has
/// no such table, record or band, or the band script does not set every field.
#[inline(never)]
pub fn read_prom_tmds_link_drive(
    mut rd32_raw: impl FnMut(u64) -> u32,
    key: u8,
    pclk_khz: u32,
) -> Option<TmdsLinkDrive> {
    // Byte reads walk the PROM sequentially: keep the last 32-bit word.
    let mut last: Option<(u64, u32)> = None;
    let mut rd32 = |addr: u64| match last {
        Some((a, w)) if a == addr => w,
        _ => {
            let w = rd32_raw(addr);
            last = Some((addr, w));
            w
        }
    };
    let (bit_off, hdr_sz, tok_sz, tok_cnt) = prom_bit_header(&mut rd32)?;
    let mut table = None;
    for i in 0..tok_cnt {
        let p = bit_off + hdr_sz + i * tok_sz;
        if prom_u8(&mut rd32, p) == TOKEN_DISPLAY && prom_u8(&mut rd32, p + 1) == 1 {
            let dptr = prom_bit_token_pointer(&mut rd32, p, tok_sz);
            // A 32-bit pointer from the PROM: compared without an addition that could wrap.
            if dptr <= IMAGE_BYTES - 2 {
                table = Some(dptr);
            }
            break;
        }
    }
    let mut rd = |off: u32| {
        if off < IMAGE_BYTES {
            prom_u8(&mut rd32, off)
        } else {
            0
        }
    };
    let table = rd_u16(&mut rd, table?);
    if table == 0 || table + 5 > IMAGE_BYTES || rd(table) != TABLE_VERSION || rd(table + 2) != 2 {
        return None;
    }
    let (hdr, count) = (u32::from(rd(table + 1)), u32::from(rd(table + 3)));
    let mut rec = None;
    for i in 0..count {
        let p = rd_u16(&mut rd, table + hdr + 2 * i);
        if p != 0 && p + 12 <= IMAGE_BYTES && rd(p) == OUTPUT_TYPE_TMDS && rd(p + 2) == key {
            rec = Some(p);
            break;
        }
    }
    let script = band_script(&mut rd, rec?, pclk_khz)?;
    let sublink = u32::from(key & 0x80 != 0);
    let drv = 0x118 + sublink * SUBLINK_STRIDE;
    let mut walk = Walk {
        rd,
        sublink,
        regs: [
            Tracked::new(drv),
            Tracked::new(drv + 4),
            Tracked::new(drv + 8),
            Tracked::new(0x144),
            Tracked::new(0x018),
            Tracked::new(0x00c),
        ],
        ops: 0,
        truncated: false,
    };
    walk.script(script, 0);
    if walk.truncated {
        return None;
    }
    let r = &walk.regs;
    if r[BAND].known & 0xff00_0000 != 0xff00_0000 {
        return None;
    }
    Some(TmdsLinkDrive {
        drive: r[DRIVE].full()?,
        drive_lane4: r[LANE4].full(),
        preemphasis: r[PRE].full()?,
        pad_band: (r[BAND].val >> 24) as u8,
        link_ctl: r[LINK_CTL].full()?,
        link_pll: r[LINK_PLL].full(),
    })
}

#[cfg(test)]
#[path = "tmds_link_script_tests.rs"]
mod tests;
