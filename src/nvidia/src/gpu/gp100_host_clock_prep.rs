//! Pure Tesla P100 (GP100) host clock/BIF first-open preparation.
//!
//! NVIDIA's 580 driver's GP100 first open runs a fixed host clock/BIF preparation after the
//! VBIOS DEVINIT state exists [A]: the ClockManager host-clock chain (`0x1370a0` state
//! check, `0x1371c8`/`0x1371cc` clear mask `0x10030003`, `0x137c00`, `0x137c10`,
//! `0x137c04`) and the OBJBIF chain (`0x8d328`, PCI config `0x154`, `0x137450`,
//! `0x8e008`, PCI config `0x658`, `0x8d324`, PCI config `0x88`, then `0x8d100`).
//! None of those operations writes a NAFLL `SW_FREQ_REQ` word, a clock/P-state table
//! or the observe-only registers (`0x1371d0/d4/d8`, `0x137270`, `0x1370b4`,
//! `0x1373bc`).
//!
//! [A] Masks and write order are the stock helper bodies (`_nv017159rm`, `_nv017161rm`,
//! `_nv017752rm`, `_nv017780rm`, `_nv020126rm`, `_nv020130rm`, `_nv021098rm`,
//! `_nv021109rm`). [O] The pre-state values and NAFLL request words are those observed
//! on a Tesla P100 PCIe 16 GB (`10de:15f8`). Evidence tags follow the rest of the
//! driver: `[A]` static stock behaviour, `[O]` observed on a P100.
//!
//! This module is pure: it validates a read snapshot, emits the ordered minimal
//! writes (only changed registers), and verifies readback. The kernel side reads the
//! registers, applies the plan and refuses fail-closed on any unexpected value or
//! failed read. The GV100 load path writes the shared RMW helpers inline
//! (`gv100_error_init`); the GP100 first-open operands differ (`+0x9dc`/`+0x9e0` in the
//! GP100 OBJBIF layout) and this module validates a complete snapshot before emitting
//! only changed words, so the encoders stay separate and pure.

use super::bar0_poll::is_pri_fault_word;
use super::nafll_clock::MAX_NAFLL_NDIV;

/// NAFLL `SW_FREQ_REQ` register addresses of the four GP100 domains (GPC, XBAR, LTC,
/// SYS) [A].
pub const NAFLL_SW_FREQ_REQ: [u32; 4] = [0x0013_2a58, 0x0013_6458, 0x0013_6258, 0x0013_6e58];

/// Stock first-open idle request words `[O]`: NDIV 32/61/61/66, mode 1,
/// upper byte `0xf0`.
pub const NAFLL_STOCK_IDLE_WORDS: [u32; 4] = [0x00f0_0204, 0x00f0_03d4, 0x00f0_03d4, 0x00f0_0424];
/// Clean nvdriver post-DEVINIT request words `[O]`: NDIV 32/60/60/65, mode 3,
/// upper byte `0x20`; the same values the P100 VBIOS DEVINIT script writes.
pub const NAFLL_NVDRIVER_S1_WORDS: [u32; 4] = [0x0020_020c, 0x0020_03cc, 0x0020_03cc, 0x0020_041c];
/// Stock P100 holder P0 request words `[O]`: NDIV 95/95/93/86, mode 1, upper `0xf0`.
pub const NAFLL_STOCK_HOLDER_WORDS: [u32; 4] = [0x00f0_05f4, 0x00f0_05f4, 0x00f0_05d4, 0x00f0_0564];

/// Stock boot mode bits `[3:2]` observed in the idle/holder request words `[O]`.
pub const NAFLL_MODE_STOCK_IDLE: u8 = 1;
/// VBIOS DEVINIT and clean nvdriver mode bits `[3:2]` `[O]`.
pub const NAFLL_MODE_BOOT: u8 = 3;
/// Stock idle/holder upper byte `[23:16]` `[O]`.
pub const NAFLL_UPPER_STOCK: u8 = 0xf0;
/// VBIOS DEVINIT and clean nvdriver upper byte `[23:16]` `[O]`.
pub const NAFLL_UPPER_BOOT: u8 = 0x20;

/// Why a NAFLL request word was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NafllRefusal {
    /// Mode `[3:2]` is neither 1 (stock idle/holder) nor 3 (VBIOS/nvdriver).
    Mode(u8),
    /// Upper byte `[23:16]` is neither `0x20` nor `0xf0`.
    Upper(u8),
    /// Low bits `[1:0]` are not zero; all observed GP100 words have zero there.
    Low2(u8),
    /// NDIV is zero or above [`MAX_NAFLL_NDIV`].
    Ndiv(u16),
}

/// Decoded NAFLL `SW_FREQ_REQ` word (`NDIV = (word >> 4) & 0x1ff`,
/// `mode = (word >> 2) & 3`, `upper = (word >> 16) & 0xff`, `low2 = word & 3`) [O].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NafllRequest {
    pub ndiv: u16,
    pub mode: u8,
    pub upper: u8,
    pub low2: u8,
}

impl NafllRequest {
    /// Decode an observed request word, refusing any mode, upper byte, low bits or
    /// NDIV that no observed GP100 word proves.
    pub const fn decode(word: u32) -> Result<Self, NafllRefusal> {
        let ndiv = ((word >> 4) & 0x1ff) as u16;
        let mode = ((word >> 2) & 3) as u8;
        let upper = ((word >> 16) & 0xff) as u8;
        let low2 = (word & 3) as u8;
        if ndiv == 0 || ndiv > MAX_NAFLL_NDIV {
            return Err(NafllRefusal::Ndiv(ndiv));
        }
        if mode != NAFLL_MODE_STOCK_IDLE && mode != NAFLL_MODE_BOOT {
            return Err(NafllRefusal::Mode(mode));
        }
        if upper != NAFLL_UPPER_STOCK && upper != NAFLL_UPPER_BOOT {
            return Err(NafllRefusal::Upper(upper));
        }
        if low2 != 0 {
            return Err(NafllRefusal::Low2(low2));
        }
        Ok(Self {
            ndiv,
            mode,
            upper,
            low2,
        })
    }

    /// Encode the fields back into a request word after the same refusal checks.
    pub const fn encode(self) -> Result<u32, NafllRefusal> {
        if self.ndiv == 0 || self.ndiv > MAX_NAFLL_NDIV {
            return Err(NafllRefusal::Ndiv(self.ndiv));
        }
        if self.mode != NAFLL_MODE_STOCK_IDLE && self.mode != NAFLL_MODE_BOOT {
            return Err(NafllRefusal::Mode(self.mode));
        }
        if self.upper != NAFLL_UPPER_STOCK && self.upper != NAFLL_UPPER_BOOT {
            return Err(NafllRefusal::Upper(self.upper));
        }
        if self.low2 != 0 {
            return Err(NafllRefusal::Low2(self.low2));
        }
        Ok((self.upper as u32) << 16
            | (self.ndiv as u32) << 4
            | (self.mode as u32) << 2
            | self.low2 as u32)
    }
}

/// PCI config space is read and written through the GPU's BAR0 config mirror at
/// `0x8_8000 + offset` (the same window the GV100 BIF chain uses) [A].
pub const PCI_CONFIG_MIRROR_BASE: u32 = 0x0008_8000;

/// Register addresses of the GP100 host clock/BIF first-open chain [A].
pub const REG_1370A0: u32 = 0x0013_70a0;
pub const REG_1370B4: u32 = 0x0013_70b4;
pub const REG_1371C8: u32 = 0x0013_71c8;
pub const REG_1371CC: u32 = 0x0013_71cc;
pub const REG_1371D0: u32 = 0x0013_71d0;
pub const REG_1371D4: u32 = 0x0013_71d4;
pub const REG_1371D8: u32 = 0x0013_71d8;
pub const REG_137270: u32 = 0x0013_7270;
pub const REG_1373BC: u32 = 0x0013_73bc;
pub const REG_137450: u32 = 0x0013_7450;
pub const REG_137C00: u32 = 0x0013_7c00;
pub const REG_137C04: u32 = 0x0013_7c04;
pub const REG_137C10: u32 = 0x0013_7c10;
pub const REG_8D100: u32 = 0x0008_d100;
pub const REG_8D324: u32 = 0x0008_d324;
pub const REG_8D328: u32 = 0x0008_d328;
pub const REG_8E008: u32 = 0x0008_e008;
/// Function 0 PCI config `0x88` through the BAR0 mirror.
pub const REG_PCI_88: u32 = PCI_CONFIG_MIRROR_BASE + 0x88;
/// Function 0 PCI config `0x154` through the BAR0 mirror.
pub const REG_PCI_154: u32 = PCI_CONFIG_MIRROR_BASE + 0x154;
/// Function 0 PCI config `0x658` through the BAR0 mirror.
pub const REG_PCI_658: u32 = PCI_CONFIG_MIRROR_BASE + 0x658;
/// Function 1 PCI config `0x88` through the BAR0 mirror (only when `BIF+0x984 > 1`).
pub const REG_PCI_88_FN1: u32 = PCI_CONFIG_MIRROR_BASE + 0x1000 + 0x88;

/// `0x1371c8` / `0x1371cc` clear mask [A].
pub const MASK_1371C8: u32 = 0x1003_0003;
/// `0x137c10` set mask [A].
pub const MASK_137C10: u32 = 0x0000_1001;
/// `0x137c00` RMW bits (clear 9:8, set 7,6,2) [A].
pub const MASK_137C00: u32 = 0x0000_03c4;
/// `0x137c04` clear mask [A].
pub const MASK_137C04: u32 = 0x0000_0003;
/// PCI config `0x154` mask (clear 6:4, set bit5) [A].
pub const MASK_PCI_154: u32 = 0x0000_0070;
/// `0x137450` affected bits (bit31 and low 20) [A].
pub const MASK_137450: u32 = 0x800f_ffff;
/// `0x8e008` affected bits (clear bit4, set bit3) [A].
pub const MASK_8E008: u32 = 0x0000_0018;
/// PCI config `0x658` affected bits [A].
pub const MASK_PCI_658: u32 = 0x0000_0f31;
/// `0x8d324` affected bits (bits 4,5,7 preserved from the old value) [A].
pub const MASK_8D324: u32 = 0xffff_ff4f;
/// PCI config `0x88` affected bit [A].
pub const MASK_PCI_88: u32 = 0x0000_0100;
/// `0x8d100` low 16 bits [A].
pub const MASK_8D100: u32 = 0x0000_ffff;

/// Stock `BIF+0x9e0` value returned by the BIF slot `0x558` helper (`_nv017356rm`) [O].
pub const GP100_BIF_9E0: u32 = 0x32a;
/// GP100 OBJBIF latency override word (`+0x9dc` in the GP100 object layout; the
/// larger GV100 layout places the same field at `+0x9ec`), 1000 us when no override is
/// present [O].
pub const GP100_BIF_LATENCY_US: u32 = 1000;
/// GP100 OBJBIF `+0x96b`; not set by the stock GP100 OBJBIF init path [O].
pub const GP100_BIF_96B: u8 = 0;
/// GP100 OBJBIF `+0x96c`; 1 when no `RML1ExitLatencyOverride` property is present [O].
pub const GP100_BIF_96C: u8 = 1;
/// GP100 OBJBIF `+0x984`; the single-function P100 PCIe 16 GB value [O].
pub const GP100_BIF_984: u32 = 1;

/// Clear `mask` bits in `old`; `None` when nothing changes.
const fn clear_mask(old: u32, mask: u32) -> Option<u32> {
    let new = old & !mask;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv020126rm` on `0x1371c8`: clear `0x10030003`, write only when changed [A].
pub const fn update_1371c8(old: u32) -> Option<u32> {
    clear_mask(old, MASK_1371C8)
}

/// `_nv020126rm` on `0x1371cc`: clear `0x10030003`, write only when changed [A].
pub const fn update_1371cc(old: u32) -> Option<u32> {
    clear_mask(old, MASK_1371C8)
}

/// `_nv020130rm` on `0x137c10`: set bits 0 and 12, write only when changed [A].
pub const fn update_137c10(old: u32) -> Option<u32> {
    let new = old | MASK_137C10;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv021098rm` on `0x137c00`: `(old & 0xfffffc3f) | 0xc4`, write only when changed [A].
pub const fn update_137c00(old: u32) -> Option<u32> {
    let new = (old & 0xffff_fc3f) | 0xc4;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv021109rm` on `0x137c04`: clear bits 1:0, write only when changed [A].
pub const fn update_137c04(old: u32) -> Option<u32> {
    clear_mask(old, MASK_137C04)
}

/// `_nv017752rm` on `0x137450`: `(old & 0x7ff00000) | (low20 & 0xfffff)`, write
/// only when changed. Clears bit 31 and keeps bits 20..30 [A].
pub const fn update_137450(old: u32, low20: u32) -> Option<u32> {
    let new = (old & 0x7ff0_0000) | (low20 & 0x000f_ffff);
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv017159rm` on `0x8d328`: `(old & 0xffff) | 0x01010000` (the stock instruction
/// deliberately discards bits 31:16), write only when changed [A].
pub const fn update_8d328(old: u32) -> Option<u32> {
    let new = (old & 0x0000_ffff) | 0x0101_0000;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv017159rm` on `0x8e008`: `(old & ~0x10) | 8`, write only when changed [A].
pub const fn update_8e008(old: u32) -> Option<u32> {
    let new = (old & !0x10) | 0x8;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv017159rm` on `0x8d324`: `(old & 0xbe) | (latency * 64000) | 0xe`, with a
/// 32-bit wrapping multiply, write only when changed [A].
pub const fn update_8d324(old: u32, bif_latency_us: u32) -> Option<u32> {
    let new = (old & 0xbe) | bif_latency_us.wrapping_mul(64_000) | 0xe;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv017161rm` on `0x8d100`: `BIF+0x96b != 0` masks the low 16 bits to `0x00ff`;
/// otherwise `old | 0xffff`. Write only when changed [A].
pub const fn update_8d100(old: u32, bif_96b: u8) -> Option<u32> {
    let new = if bif_96b != 0 {
        (old & 0xffff_0000) | 0x00ff
    } else {
        old | 0xffff
    };
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv017159rm` PCI config `0x88`: set bit 8, write only when changed [A].
pub const fn update_pci_88(old: u32) -> Option<u32> {
    let new = old | 0x100;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv017159rm` PCI config `0x154`: only when `BIF+0x96c == 1`,
/// `(old & 0xffffff8f) | 0x20`, write only when changed [A].
pub const fn update_pci_154(old: u32, bif_96c: u8) -> Option<u32> {
    if bif_96c != 1 {
        return None;
    }
    let new = (old & 0xffff_ff8f) | 0x20;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv017159rm` PCI config `0x658`: `(old & 0xffffffce) | 0xf04`, write only when
/// changed [A].
pub const fn update_pci_658(old: u32) -> Option<u32> {
    let new = (old & 0xffff_ffce) | 0xf04;
    if new != old {
        Some(new)
    } else {
        None
    }
}

/// `_nv017780rm` policy inputs (separate BIF/power flow, not substituted for
/// `_nv017752rm` in the first-open plan) [A].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv017780Inputs {
    /// `true` for the flag-1 caller (`_nv029088rm`), `false` for flag 0 (`_nv029089rm`).
    pub flag: bool,
    /// `BIF+0x94e`; a nonzero value suppresses every write.
    pub bif_94e: u8,
    /// `GPU+0x22c0 != 0`; an absent object suppresses every write.
    pub gpu_22c0_present: bool,
    pub old_137450: u32,
    pub old_pci_154: u32,
    pub bif_9e0: u32,
    pub aux_250: u32,
    pub bif_96c: u8,
    pub bif_9b0: u32,
    pub bif_9a8: u32,
}

/// Result of the `_nv017780rm` policy: `None` means that register is not written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv017780Writes {
    pub reg_137450: Option<u32>,
    pub pci_154: Option<u32>,
    pub bif_9b0: Option<u32>,
    pub bif_9a8: Option<u32>,
}

impl Nv017780Writes {
    pub const NONE: Self = Self {
        reg_137450: None,
        pci_154: None,
        bif_9b0: None,
        bif_9a8: None,
    };
}

/// Pure `_nv017780rm` policy for both flag values [A]. Not part of the first-open plan.
pub const fn nv017780_policy(input: &Nv017780Inputs) -> Nv017780Writes {
    if input.bif_94e != 0 || !input.gpu_22c0_present {
        return Nv017780Writes::NONE;
    }
    if input.flag {
        let new_137450 =
            (input.old_137450 & 0xfff0_0000) | (input.aux_250 & 0x000f_ffff) | 0x8000_0000;
        Nv017780Writes {
            reg_137450: Some(new_137450),
            pci_154: None,
            bif_9b0: Some(input.bif_9b0 | 0x8000_0000),
            bif_9a8: None,
        }
    } else {
        let new_137450 = (input.old_137450 & 0x7ff0_0000) | (input.bif_9e0 & 0x000f_ffff);
        let (pci_154, bif_9a8) = if input.bif_96c == 1 {
            (
                Some((input.old_pci_154 & !0x70) | 0x40),
                Some((input.bif_9a8 & !0x70) | 0x40),
            )
        } else {
            (None, None)
        };
        Nv017780Writes {
            reg_137450: Some(new_137450),
            pci_154,
            bif_9b0: Some(input.bif_9b0 & !0x8000_0000),
            bif_9a8,
        }
    }
}

/// Decoded `0x1371d0/d4/d8` divider word ([A] stock helper result, [O] on a P100).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DividerWord {
    /// Boot VBIOS DEVINIT value of `0x1371d0`: `0x87100002`.
    BootGpc,
    /// Boot VBIOS DEVINIT value of `0x1371d4`/`0x1371d8`: `0x87100000`.
    BootZero,
    /// Stock holder P0 divider `0x87100202` (div-2.0); never copied as boot state.
    P0Div2,
}

/// Decode an observed `0x1371d0/d4/d8` word; `None` for anything unproven.
pub const fn decode_divider_word(word: u32) -> Option<DividerWord> {
    match word {
        0x8710_0002 => Some(DividerWord::BootGpc),
        0x8710_0000 => Some(DividerWord::BootZero),
        0x8710_0202 => Some(DividerWord::P0Div2),
        _ => None,
    }
}

/// Mask preserving the prefix and clearing the two 6-bit divider fields (`[13:8]` and
/// `[5:0]`) in the P0 divider words [A].
pub const P0_LDIV_MASK: u32 = 0xffff_c0c0;
/// Both 6-bit divider fields set to 2 [A].
pub const P0_LDIV_VALUE: u32 = 0x0000_0202;
/// The proven post-`CLK_SET` P0 divider word (`0x8710_0002`/`0x8710_0000` -> `0x8710_0202`)
/// [A]/[O].
pub const P0_LDIV_TARGET: u32 = 0x8710_0202;
/// The three divider registers updated after the P0 nominal `CLK_SET`, in ascending order
/// [A].
pub const P0_LDIV_REGS: [u32; 3] = [REG_1371D0, REG_1371D4, REG_1371D8];

/// The proven stock post-`CLK_SET` P0 divider update: `(old & P0_LDIV_MASK) | P0_LDIV_VALUE`,
/// with strict accepted pre-states per slot [A]/[O]: `0x1371d0` (slot 0) allows boot
/// `0x8710_0002` or the target `0x8710_0202`, while `0x1371d4`/`0x1371d8` (slots 1/2) allow
/// boot `0x8710_0000` or the target `0x8710_0202`. Anything else (including the cold
/// sentinel `0x0110_0000`, a wrong slot word, `0x8710_0606`/`0x8710_0001`/`0x8710_0200` or
/// a different prefix) is refused. The first-open host prep still treats these registers as
/// observe-only; only a guarded post-`CLK_SET` P0 step may write them.
pub const fn p0_ldiv_update(old: u32, slot: usize) -> Option<u32> {
    let expected = match slot {
        0 => old == 0x8710_0002 || old == P0_LDIV_TARGET,
        1 | 2 => old == 0x8710_0000 || old == P0_LDIV_TARGET,
        _ => false,
    };
    if !expected {
        return None;
    }
    Some((old & P0_LDIV_MASK) | P0_LDIV_VALUE)
}

/// Decoded `0x137270` clock-control word ([A] stock helpers, [O] on a P100).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockControl137270 {
    /// VBIOS boot / nvdriver value `0x87100006`.
    Boot6,
    /// Stock holder P0 value `0x87100003`.
    P0Three,
}

/// Decode an observed `0x137270` word; `None` for anything unproven.
pub const fn decode_137270(word: u32) -> Option<ClockControl137270> {
    match word {
        0x8710_0006 => Some(ClockControl137270::Boot6),
        0x8710_0003 => Some(ClockControl137270::P0Three),
        _ => None,
    }
}

/// Decoded observe-only `0x1370b4` word ([A]/[O]); no writer is proven.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed1370b4 {
    /// Stock P100 value `0x00008000`.
    Stock8000,
    /// Clean nvdriver cold/post-DEVINIT value `0x01ff8000`.
    Cold1ff8000,
}

/// Decode an observed `0x1370b4` word; `None` for anything unproven.
pub const fn decode_1370b4(word: u32) -> Option<Observed1370b4> {
    match word {
        0x0000_8000 => Some(Observed1370b4::Stock8000),
        0x01ff_8000 => Some(Observed1370b4::Cold1ff8000),
        _ => None,
    }
}

/// Decoded observe-only `0x1373bc` live status word ([A]/[O]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed1373bc {
    /// Clean nvdriver post-DEVINIT value `0x1380`.
    Nv1380,
    /// Stock first-open value `0x1358`.
    Stock1358,
    /// Stock query value `0x136c`.
    Stock136c,
    /// Stock later value `0x1308`.
    Stock1308,
}

/// Decode an observed `0x1373bc` word; `None` for anything unproven.
pub const fn decode_1373bc(word: u32) -> Option<Observed1373bc> {
    match word {
        0x1380 => Some(Observed1373bc::Nv1380),
        0x1358 => Some(Observed1373bc::Stock1358),
        0x136c => Some(Observed1373bc::Stock136c),
        0x1308 => Some(Observed1373bc::Stock1308),
        _ => None,
    }
}

/// True for the observe-only registers: never written by the prep.
pub const fn observe_only(reg: u32) -> bool {
    matches!(
        reg,
        REG_1371D0 | REG_1371D4 | REG_1371D8 | REG_137270 | REG_1370B4 | REG_1373BC
    )
}

/// True for the only registers the first-open prep is allowed to write.
pub const fn write_permitted(reg: u32) -> bool {
    matches!(
        reg,
        REG_1371C8
            | REG_1371CC
            | REG_137C00
            | REG_137C10
            | REG_137C04
            | REG_137450
            | REG_8D328
            | REG_8D324
            | REG_8E008
            | REG_8D100
            | REG_PCI_88
            | REG_PCI_154
            | REG_PCI_658
            | REG_PCI_88_FN1
    )
}

/// Snapshot field identity; the low byte of a refusal note is this id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HostClockField {
    Reg1370a0 = 1,
    Reg1371c8 = 2,
    Reg1371cc = 3,
    Reg137c00 = 4,
    Reg137c04 = 5,
    Reg137c10 = 6,
    Reg137450 = 7,
    Reg8d324 = 8,
    Reg8d328 = 9,
    Reg8e008 = 10,
    Reg8d100 = 11,
    Pci88 = 12,
    Pci154 = 13,
    Pci658 = 14,
    Pci88Fn1 = 15,
    Bif9e0 = 16,
    BifLatencyUs = 17,
    Bif96b = 18,
    Bif96c = 19,
    Bif984 = 20,
    Observe1371d0 = 21,
    Observe1371d4 = 22,
    Observe1371d8 = 23,
    Observe137270 = 24,
    Observe1370b4 = 25,
    Observe1373bc = 26,
}

impl HostClockField {
    pub const fn id(self) -> u8 {
        self as u8
    }
}

/// A refused snapshot or plan. The field is the offending read; no write is emitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostClockRefusal {
    /// The field held a value the stock first-open path does not prove.
    Unexpected { field: HostClockField, value: u32 },
    /// `BIF+0x984 > 1` requires function 1's PCI config `0x88` read.
    MissingPci88Fn1,
    /// Internal bound; the plan never has more writes than [`MAX_WRITES`].
    TooManyWrites,
}

impl HostClockRefusal {
    pub const fn field(self) -> Option<HostClockField> {
        match self {
            Self::Unexpected { field, .. } => Some(field),
            Self::MissingPci88Fn1 => Some(HostClockField::Pci88Fn1),
            Self::TooManyWrites => None,
        }
    }

    /// Low byte for the bringup note (`0` when no field applies).
    pub const fn field_id(self) -> u8 {
        match self.field() {
            Some(field) => field.id(),
            None => 0,
        }
    }
}

/// The read snapshot the plan validates [O]. `pci_88_fn1` is only needed when
/// `bif_984 > 1`; the P100 PCIe 16 GB is single-function (`bif_984 == 1`).
#[derive(Clone, Copy, Debug)]
pub struct HostClockSnapshot {
    pub reg_1370a0: u32,
    pub reg_1371c8: u32,
    pub reg_1371cc: u32,
    pub reg_137c00: u32,
    pub reg_137c04: u32,
    pub reg_137c10: u32,
    pub reg_137450: u32,
    pub reg_8d324: u32,
    pub reg_8d328: u32,
    pub reg_8e008: u32,
    pub reg_8d100: u32,
    pub pci_88: u32,
    pub pci_154: u32,
    pub pci_658: u32,
    pub pci_88_fn1: Option<u32>,
    pub bif_9e0: u32,
    /// GP100 OBJBIF latency override word (`+0x9dc`; GV100 `+0x9ec`).
    pub bif_latency_us: u32,
    pub bif_96b: u8,
    pub bif_96c: u8,
    pub bif_984: u32,
    pub observe_1371d0: u32,
    pub observe_1371d4: u32,
    pub observe_1371d8: u32,
    pub observe_137270: u32,
    pub observe_1370b4: u32,
    pub observe_1373bc: u32,
}

/// One ordered register write: `value` is the full word to write, `mask` the bits
/// the operation can change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Write {
    pub reg: u32,
    pub mask: u32,
    pub value: u32,
}

impl Write {
    pub const EMPTY: Self = Self {
        reg: 0,
        mask: 0,
        value: 0,
    };
}

/// Maximum ordered writes in one plan.
pub const MAX_WRITES: usize = 14;

/// Ordered minimal first-open plan. Only registers whose value changes are included.
#[derive(Clone, Copy, Debug)]
pub struct HostClockPrepPlan {
    writes: [Write; MAX_WRITES],
    count: u8,
}

fn validate_snapshot(s: &HostClockSnapshot) -> Result<(), HostClockRefusal> {
    let unexpected =
        |field: HostClockField, value: u32| HostClockRefusal::Unexpected { field, value };
    if s.reg_1370a0 != 0x0003_0005 {
        return Err(unexpected(HostClockField::Reg1370a0, s.reg_1370a0));
    }
    if s.reg_1371c8 & !MASK_1371C8 != 0 {
        return Err(unexpected(HostClockField::Reg1371c8, s.reg_1371c8));
    }
    if s.reg_1371cc & !MASK_1371C8 != 0 {
        return Err(unexpected(HostClockField::Reg1371cc, s.reg_1371cc));
    }
    if s.reg_137c00 & !MASK_137C00 != 0 {
        return Err(unexpected(HostClockField::Reg137c00, s.reg_137c00));
    }
    if s.reg_137c04 & !MASK_137C04 != 0 {
        return Err(unexpected(HostClockField::Reg137c04, s.reg_137c04));
    }
    if s.reg_137c10 & !0x0003_1031 != 0 {
        return Err(unexpected(HostClockField::Reg137c10, s.reg_137c10));
    }
    if s.reg_137450 != 0x8000_032a && s.reg_137450 != 0x0000_032a {
        return Err(unexpected(HostClockField::Reg137450, s.reg_137450));
    }
    if is_pri_fault_word(s.reg_8d324) {
        return Err(unexpected(HostClockField::Reg8d324, s.reg_8d324));
    }
    if is_pri_fault_word(s.reg_8d328) {
        return Err(unexpected(HostClockField::Reg8d328, s.reg_8d328));
    }
    if is_pri_fault_word(s.reg_8e008) {
        return Err(unexpected(HostClockField::Reg8e008, s.reg_8e008));
    }
    if is_pri_fault_word(s.reg_8d100) {
        return Err(unexpected(HostClockField::Reg8d100, s.reg_8d100));
    }
    if is_pri_fault_word(s.pci_88) {
        return Err(unexpected(HostClockField::Pci88, s.pci_88));
    }
    if is_pri_fault_word(s.pci_154) {
        return Err(unexpected(HostClockField::Pci154, s.pci_154));
    }
    if is_pri_fault_word(s.pci_658) {
        return Err(unexpected(HostClockField::Pci658, s.pci_658));
    }
    if let Some(value) = s.pci_88_fn1 {
        if is_pri_fault_word(value) {
            return Err(unexpected(HostClockField::Pci88Fn1, value));
        }
    }
    if s.bif_9e0 != GP100_BIF_9E0 {
        return Err(unexpected(HostClockField::Bif9e0, s.bif_9e0));
    }
    if s.bif_latency_us == 0 {
        return Err(unexpected(HostClockField::BifLatencyUs, s.bif_latency_us));
    }
    if s.bif_96b > 1 {
        return Err(unexpected(HostClockField::Bif96b, u32::from(s.bif_96b)));
    }
    if s.bif_96c > 1 {
        return Err(unexpected(HostClockField::Bif96c, u32::from(s.bif_96c)));
    }
    if s.bif_984 == 0 {
        return Err(unexpected(HostClockField::Bif984, s.bif_984));
    }
    if s.bif_984 > 1 && s.pci_88_fn1.is_none() {
        return Err(HostClockRefusal::MissingPci88Fn1);
    }
    if decode_divider_word(s.observe_1371d0) != Some(DividerWord::BootGpc) {
        return Err(unexpected(HostClockField::Observe1371d0, s.observe_1371d0));
    }
    if decode_divider_word(s.observe_1371d4) != Some(DividerWord::BootZero) {
        return Err(unexpected(HostClockField::Observe1371d4, s.observe_1371d4));
    }
    if decode_divider_word(s.observe_1371d8) != Some(DividerWord::BootZero) {
        return Err(unexpected(HostClockField::Observe1371d8, s.observe_1371d8));
    }
    if decode_137270(s.observe_137270) != Some(ClockControl137270::Boot6) {
        return Err(unexpected(HostClockField::Observe137270, s.observe_137270));
    }
    if decode_1370b4(s.observe_1370b4).is_none() {
        return Err(unexpected(HostClockField::Observe1370b4, s.observe_1370b4));
    }
    if s.observe_1373bc > 0xffff || is_pri_fault_word(s.observe_1373bc) {
        return Err(unexpected(HostClockField::Observe1373bc, s.observe_1373bc));
    }
    Ok(())
}

impl HostClockPrepPlan {
    /// Blank plan with no writes. Test-only; a kernel caller allocates a zeroed plan
    /// on the heap and fills it with [`build_into`](Self::build_into).
    #[cfg(test)]
    #[inline(never)]
    pub fn blank() -> Self {
        Self {
            writes: core::array::from_fn(|_| core::hint::black_box(Write::EMPTY)),
            count: 0,
        }
    }

    /// Validate `snapshot` and fill this plan with the ordered minimal writes.
    /// Any unexpected pre-state or missing read refuses; the caller then emits
    /// zero writes. Writing into an existing plan avoids a large struct copy.
    #[inline(never)]
    pub fn build_into(&mut self, snapshot: &HostClockSnapshot) -> Result<(), HostClockRefusal> {
        validate_snapshot(snapshot)?;
        self.count = 0;
        let mut push = |reg: u32, mask: u32, value: u32| -> Result<(), HostClockRefusal> {
            if !write_permitted(reg) {
                return Err(HostClockRefusal::TooManyWrites);
            }
            if usize::from(self.count) >= MAX_WRITES {
                return Err(HostClockRefusal::TooManyWrites);
            }
            self.writes[usize::from(self.count)] = Write { reg, mask, value };
            self.count += 1;
            Ok(())
        };
        // [A] ClockManager chain: _nv021354rm (0x1370a0 checked above, no write),
        // _nv020126rm (0x1371c8, 0x1371cc, tail _nv021098rm 0x137c00),
        // 0x137c10, then _nv021109rm (0x137c04).
        if let Some(value) = update_1371c8(snapshot.reg_1371c8) {
            push(REG_1371C8, MASK_1371C8, value)?;
        }
        if let Some(value) = update_1371cc(snapshot.reg_1371cc) {
            push(REG_1371CC, MASK_1371C8, value)?;
        }
        if let Some(value) = update_137c00(snapshot.reg_137c00) {
            push(REG_137C00, MASK_137C00, value)?;
        }
        if let Some(value) = update_137c10(snapshot.reg_137c10) {
            push(REG_137C10, MASK_137C10, value)?;
        }
        if let Some(value) = update_137c04(snapshot.reg_137c04) {
            push(REG_137C04, MASK_137C04, value)?;
        }
        // [A] OBJBIF chain _nv017159rm -> _nv017752rm.
        if let Some(value) = update_8d328(snapshot.reg_8d328) {
            push(REG_8D328, 0xffff_0000, value)?;
        }
        if let Some(value) = update_pci_154(snapshot.pci_154, snapshot.bif_96c) {
            push(REG_PCI_154, MASK_PCI_154, value)?;
        }
        if let Some(value) = update_137450(snapshot.reg_137450, snapshot.bif_9e0) {
            push(REG_137450, MASK_137450, value)?;
        }
        if let Some(value) = update_8e008(snapshot.reg_8e008) {
            push(REG_8E008, MASK_8E008, value)?;
        }
        if let Some(value) = update_pci_658(snapshot.pci_658) {
            push(REG_PCI_658, MASK_PCI_658, value)?;
        }
        if let Some(value) = update_8d324(snapshot.reg_8d324, snapshot.bif_latency_us) {
            push(REG_8D324, MASK_8D324, value)?;
        }
        if let Some(value) = update_pci_88(snapshot.pci_88) {
            push(REG_PCI_88, MASK_PCI_88, value)?;
        }
        if snapshot.bif_984 > 1 {
            let Some(fn1) = snapshot.pci_88_fn1 else {
                return Err(HostClockRefusal::MissingPci88Fn1);
            };
            if let Some(value) = update_pci_88(fn1) {
                push(REG_PCI_88_FN1, MASK_PCI_88, value)?;
            }
        }
        // _nv017161rm wrapper after _nv017159rm.
        if let Some(value) = update_8d100(snapshot.reg_8d100, snapshot.bif_96b) {
            push(REG_8D100, MASK_8D100, value)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn from_snapshot(snapshot: &HostClockSnapshot) -> Result<Self, HostClockRefusal> {
        let mut plan = Self::blank();
        plan.build_into(snapshot)?;
        Ok(plan)
    }

    pub fn writes(&self) -> &[Write] {
        &self.writes[..usize::from(self.count)]
    }

    pub fn count(&self) -> usize {
        usize::from(self.count)
    }

    /// Verify a post-write snapshot: every emitted write must read back its exact
    /// planned value. Returns the failing write index.
    pub fn verify_readback(&self, post: &HostClockSnapshot) -> Result<(), u8> {
        for (index, write) in self.writes().iter().enumerate() {
            let actual = match write.reg {
                REG_1371C8 => post.reg_1371c8,
                REG_1371CC => post.reg_1371cc,
                REG_137C00 => post.reg_137c00,
                REG_137C10 => post.reg_137c10,
                REG_137C04 => post.reg_137c04,
                REG_8D328 => post.reg_8d328,
                REG_PCI_154 => post.pci_154,
                REG_137450 => post.reg_137450,
                REG_8E008 => post.reg_8e008,
                REG_PCI_658 => post.pci_658,
                REG_8D324 => post.reg_8d324,
                REG_PCI_88 => post.pci_88,
                REG_PCI_88_FN1 => match post.pci_88_fn1 {
                    Some(value) => value,
                    None => return Err(index as u8),
                },
                REG_8D100 => post.reg_8d100,
                _ => return Err(index as u8),
            };
            if actual != write.value {
                return Err(index as u8);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "gp100_host_clock_prep_tests.rs"]
mod tests;
