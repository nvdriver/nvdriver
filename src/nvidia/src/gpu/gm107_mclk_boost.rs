//! Clean-room GDDR5 MCLK P0 transition and P8 restore for the Quadro K2200
//! (`GM107GL`, `10de:13ba`, subsystem `10de:1097`, ramcfg strap `4`,
//! VBIOS `82.07.A4.00.01`).
//!
//! Provenance (`CONTRIBUTING.md`):
//! - `[O]` Physical silicon register captures on Quadro K2200 (`10de:13ba`,
//!   `10de:1097`, ramcfg strap `4`, 2 active FBPA partitions) before/after
//!   idle P8 (`405 MHz`) <-> P0 (`2505.6 MHz`, `ref_n1 = 57`, `dram_n2 = 24`)
//!   transitions, plus live `64 MiB x 8` D2D integrity checks (`0 mismatches`).
//! - All large timing/PHY/arbiter/training tables stay in `.rodata` to keep
//!   kernel stack frames bounded (`<= 1,024` bytes).
//! - No proprietary NVIDIA source or machine code is copied.
//!
//! The caller must hold exclusive register, clock, and memory-controller access
//! (no active display scanout, no active CUDA channels) from boost through
//! restore.

use super::hbm_clock::is_bus_error;
use super::registers::RegisterIo;
use nv_rs_abi::NvStatus;

const BOOT0: u32 = 0x00_0000;
const CRYSTAL_STRAP: u32 = 0x10_1000;
const FUSE_FBPA_PARTS: u32 = 0x02_2438;

const HOST_PAUSE_1620: u32 = 0x00_1620;
const HOST_PAUSE_26F0: u32 = 0x00_26f0;
#[cfg(test)]
const PMU_OUTPUT: u32 = 0x10_a7c0;
#[cfg(test)]
const PMU_OUTPUT_SET: u32 = 0x10_a7e0;
#[cfg(test)]
const PMU_OUTPUT_CLR: u32 = 0x10_a7e4;
#[cfg(test)]
const PMU_FB_PAUSE_BIT: u32 = 1 << 2;
const DISP_FB_LOCK: u32 = 0x62_c000;

const DRAMPLL_CFG: u32 = 0x13_2000;
const DRAMPLL_COEFF: u32 = 0x13_2004;
const REFMPLL_CFG: u32 = 0x13_2020;
const REFMPLL_COEFF: u32 = 0x13_2024;
const REFMPLL_CFG2: u32 = 0x13_2028;
const REFMPLL_MODE: u32 = 0x13_202c;
const REFMPLL_SSD0: u32 = 0x13_2030;
const REFMPLL_SSD1: u32 = 0x13_2034;
const REFMPLL_SYNC: u32 = 0x13_2040;
const MCLK_REF_SRC: u32 = 0x13_7320;
const MCLK_PLL_LOCK: u32 = 0x13_7390;
const MCLK_DIV: u32 = 0x13_73ec;
const MCLK_MODE_SEL: u32 = 0x13_73f0;
const MCLK_SRC_SEL: u32 = 0x13_73f4;

const PLL_LOCK_REF: u32 = 1 << 17;
const PLL_LOCK_DRAM: u32 = 1 << 1;

const FBPA_SELF_REF: u32 = 0x10_f090;
const FBPA_CFG0: u32 = 0x10_f200;
const FBPA_REFCTRL: u32 = 0x10_f210;
const FBPA_CONFIG10: u32 = 0x10_f248;
const FBPA_TIMING11: u32 = 0x10_f250;
const FBPA_TIMING0: u32 = 0x10_f290;
const FBPA_TIMING1: u32 = 0x10_f294;
const FBPA_TIMING2: u32 = 0x10_f298;
const FBPA_TIMING3: u32 = 0x10_f29c;
const FBPA_TIMING4: u32 = 0x10_f2a0;
const FBPA_TIMING5: u32 = 0x10_f2a4;
const FBPA_TIMING6: u32 = 0x10_f2a8;
const FBPA_TIMING7: u32 = 0x10_f2ac;
const FBPA_TIMING8: u32 = 0x10_f2cc;
const FBPA_TIMING9: u32 = 0x10_f2e8;
const FBPA_REFRESH: u32 = 0x10_f310;
const FBPA_PRECHARGE: u32 = 0x10_f314;
const FBPA_NOP: u32 = 0x10_f318;

const FBPA_MR0: u32 = 0x10_f300;
const FBPA_MR1: u32 = 0x10_f330;
const FBPA_MR3: u32 = 0x10_f338;
const FBPA_MR5: u32 = 0x10_f340;
const FBPA_MR6: u32 = 0x10_f344;
const FBPA_MR7: u32 = 0x10_f348;
const FBPA_MR8: u32 = 0x10_f354;

const FBPA_ARB_400: u32 = 0x10_f400;
const FBPA_ARB_410: u32 = 0x10_f410;
const FBPA_ARB_420: u32 = 0x10_f420;
const FBPA_ARB_440: u32 = 0x10_f440;
const FBPA_ARB_444: u32 = 0x10_f444;
const FBPA_ARB_468: u32 = 0x10_f468;

const FBIO_CFG0: u32 = 0x10_f60c;
const FBIO_BYTE_610: u32 = 0x10_f610;
const FBIO_BYTE_614: u32 = 0x10_f614;
const FBIO_SHADOW_SEL: u32 = 0x10_f65c;
const FBIO_DELAY_698: u32 = 0x10_f698;
const FBIO_DELAY_69C: u32 = 0x10_f69c;
const FBIO_DELAY_6B8: u32 = 0x10_f6b8;
const FBIO_DELAY_6BC: u32 = 0x10_f6bc;

const FBIO_SPARE_800: u32 = 0x10_f800;
const FBIO_CFG1: u32 = 0x10_f808;
const FBIO_CFG2: u32 = 0x10_f824;
const FBIO_CFG3: u32 = 0x10_f82c;
const FBIO_CFG4: u32 = 0x10_f830;
const FBIO_CFG_870: u32 = 0x10_f870;
const FBIO_TRAIN_910: u32 = 0x10_f910;
const FBIO_TRAIN_914: u32 = 0x10_f914;
const FBIO_TRAIN_978: u32 = 0x10_f978;
const FBIO_TRAIN_STATUS0: u32 = 0x11_0974;
const FBIO_TRAIN_STATUS1: u32 = 0x11_1974;

const LTC_CFG_778: u32 = 0x10_0778;

/// PCI device ID for the Quadro K2200 (`GM107GL`).
pub const K2200_PCI_DEVICE: u16 = 0x13ba;
/// PCI subsystem ID for the NVIDIA Quadro K2200 (`10de:1097`), packed as
/// `(subsystem_device << 16) | subsystem_vendor`.
pub const K2200_SUBSYSTEM_ID: u32 = 0x1097_10de;
const GM107_BOOT0_CHIP: u32 = 0x117;
const K2200_RAMCFG_STRAP: u32 = 4;

const REF_N1_MIN: u8 = 54;
const REF_N1_MAX: u8 = 58;
const DRAM_N2_MIN: u8 = 24;
const DRAM_N2_MAX: u8 = 28;
const K2200_P0_REF_SSD0_HI: u32 = 0x1000_0000;
const K2200_P0_REF_SSD1: u32 = 0x0894_1000;

const PLL_LOCK_WAIT_US: u32 = 2_000;
const TRAIN_WAIT_US: u32 = 2_000;
const POLL_STEP_US: u32 = 10;

/// K2200 VBIOS `RamMap` shadow bank init script for mode 1 (strap 4).
static MODE1_SHADOW: [(u32, u32); 8] = [
    (0x11_e67c, 0xfff1_0000),
    (0x11_e708, 0x0003_0002),
    (0x11_e6a0, 0x0202_0202),
    (0x11_e6a4, 0x0202_0202),
    (0x11_e6a8, 0x0000_0000),
    (0x11_e6ac, 0x0000_0000),
    (0x11_e6b0, 0x0505_0505),
    (0x11_e6b4, 0x0505_0505),
];

/// K2200 VBIOS `RamMap` shadow bank init script for mode 2 (strap 4).
static MODE2_SHADOW: [(u32, u32); 8] = [
    (0x11_e67c, 0xfff0_0000),
    (0x11_e708, 0x0003_0552),
    (0x11_e6a0, 0x0000_0000),
    (0x11_e6a4, 0x0000_0000),
    (0x11_e6a8, 0x0303_0303),
    (0x11_e6ac, 0x0303_0303),
    (0x11_e6b0, 0x0505_0505),
    (0x11_e6b4, 0x0505_0505),
];

/// K2200 VBIOS `M0209[7]` 32-bit training pattern remap table.
static REMAP_M0209_7: [u32; 12] = [
    0x0000_0000,
    0xffff_ffff,
    0x5555_5555,
    0xaaaa_aaaa,
    0x3333_3333,
    0xcccc_cccc,
    0xf0f0_f0f0,
    0x0f0f_0f0f,
    0x00ff_00ff,
    0xff00_ff00,
    0x0000_ffff,
    0xffff_0000,
];

/// K2200 VBIOS `M0209[0]` (type 0x04) pattern index table (modulo 95).
static IDX_TYPE04: [u8; 95] = [
    0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3,
    10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9,
    8, 9, 8, 9, 8, 9, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3,
    2, 3, 2, 3, 2,
];

/// K2200 VBIOS `M0209[3]` (types 0x06..=0x09) 6-entry repeating nibble pattern.
static RAW_6: [u8; 6] = [0, 15, 15, 0, 15, 0];

/// K2200 P0 FBPA timing registers (`timing[5]`), verified against live P0 capture.
static P0_TIMINGS: [(u32, u32); 11] = [
    (FBPA_CONFIG10, 0x0d0a_44d4),
    (FBPA_TIMING0, 0x144a_7e37),
    (FBPA_TIMING1, 0x24f5_0292),
    (FBPA_TIMING2, 0x8c13_0800),
    (FBPA_TIMING3, 0x2200_32ef),
    (FBPA_TIMING4, 0x4363_0033),
    (FBPA_TIMING5, 0xa6f2_70c2),
    (FBPA_TIMING6, 0x0000_860f),
    (FBPA_TIMING7, 0x0034_bc00),
    (FBPA_TIMING8, 0x0d07_3400),
    (FBPA_TIMING9, 0x0000_0007),
];

/// K2200 P0 arbiter registers, verified against live P0 capture.
static P0_ARBITER: [(u32, u32); 6] = [
    (FBPA_ARB_468, 0x0005_0050),
    (FBPA_ARB_420, 0x0000_0143),
    (FBPA_ARB_400, 0x0000_170f),
    (FBPA_ARB_410, 0x3000_f507),
    (FBPA_ARB_440, 0x22f2_ff10),
    (FBPA_ARB_444, 0x04cc_003f),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm107MclkTarget {
    pub ref_n1: u8,
    pub dram_n2: u8,
}

impl Gm107MclkTarget {
    pub const STOCK_P0: Self = Self {
        ref_n1: 57,
        dram_n2: 24,
    };

    pub const fn is_valid(self) -> bool {
        self.ref_n1 >= REF_N1_MIN
            && self.ref_n1 <= REF_N1_MAX
            && self.dram_n2 >= DRAM_N2_MIN
            && self.dram_n2 <= DRAM_N2_MAX
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MclkError {
    UnsupportedBoard,
    InvalidTarget,
    UnexpectedState { offset: u32, value: u32 },
    Register { offset: u32, status: NvStatus },
    Readback { offset: u32, value: u32 },
    Timeout { offset: u32 },
}

impl MclkError {
    pub const fn to_note_tag(&self) -> u32 {
        match *self {
            Self::UnsupportedBoard => 0x1000_0001,
            Self::InvalidTarget => 0x1000_0002,
            Self::UnexpectedState { offset, .. } => 0x2000_0000 | (offset & 0x00ff_ffff),
            Self::Register { offset, .. } => 0x3000_0000 | (offset & 0x00ff_ffff),
            Self::Readback { offset, .. } => 0x4000_0000 | (offset & 0x00ff_ffff),
            Self::Timeout { offset } => 0x5000_0000 | (offset & 0x00ff_ffff),
        }
    }
}

/// Captured P8 register state needed to return cleanly from P0/OC to idle P8.
#[must_use = "retain this state until MCLK is restored to P8"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedK2200Mclk {
    pub fb_pause_acked: bool,
    arb_400: u32,
    arb_410: u32,
    arb_420: u32,
    arb_440: u32,
    arb_444: u32,
    arb_468: u32,
    ref_coeff: u32,
    ref_ssd0: u32,
    ref_ssd1: u32,
    dram_coeff: u32,
    timings: [u32; 11],
    r10f250: u32,
    r10f610: u32,
    r10f614: u32,
    r10f698: u32,
    r10f69c: u32,
    r10f808: u32,
    r10f870: u32,
    r100778: u32,
    r10f978: u32,
    mr0: u32,
    mr1: u32,
    mr3: u32,
    mr5: u32,
    mr6: u32,
    mr7: u32,
    mr8: u32,
}

impl SavedK2200Mclk {
    pub const EMPTY: Self = Self {
        fb_pause_acked: false,
        arb_400: 0,
        arb_410: 0,
        arb_420: 0,
        arb_440: 0,
        arb_444: 0,
        arb_468: 0,
        ref_coeff: 0,
        ref_ssd0: 0,
        ref_ssd1: 0,
        dram_coeff: 0,
        timings: [0; 11],
        r10f250: 0,
        r10f610: 0,
        r10f614: 0,
        r10f698: 0,
        r10f69c: 0,
        r10f808: 0,
        r10f870: 0,
        r100778: 0,
        r10f978: 0,
        mr0: 0,
        mr1: 0,
        mr3: 0,
        mr5: 0,
        mr6: 0,
        mr7: 0,
        mr8: 0,
    };
}

#[derive(Clone, Copy, Debug)]
struct FbBlockGuard {
    #[cfg(test)]
    r1620: u32,
    #[cfg(test)]
    r26f0: u32,
    r62c000: u32,
    fb_pause_acked: bool,
}

fn rd(io: &mut impl RegisterIo, offset: u32) -> Result<u32, MclkError> {
    let value = io
        .read32(offset)
        .map_err(|status| MclkError::Register { offset, status })?;
    if is_bus_error(value) {
        return Err(MclkError::Readback { offset, value });
    }
    Ok(value)
}

fn wr(io: &mut impl RegisterIo, offset: u32, value: u32) -> Result<(), MclkError> {
    io.write32(offset, value)
        .map_err(|status| MclkError::Register { offset, status })
}

fn mask_wr(io: &mut impl RegisterIo, offset: u32, mask: u32, data: u32) -> Result<u32, MclkError> {
    let prev = rd(io, offset)?;
    let next = (prev & !mask) | data;
    wr(io, offset, next)?;
    Ok(prev)
}

fn poll_eq(
    io: &mut impl RegisterIo,
    offset: u32,
    mask: u32,
    expected: u32,
    timeout_us: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    let mut waited = 0u32;
    loop {
        if (rd(io, offset)? & mask) == expected {
            return Ok(());
        }
        if waited >= timeout_us {
            return Err(MclkError::Timeout { offset });
        }
        delay_us(POLL_STEP_US);
        waited = waited.saturating_add(POLL_STEP_US);
    }
}

#[inline(never)]
fn fb_block(
    io: &mut impl RegisterIo,
    _delay_us: &mut impl FnMut(u32),
) -> Result<FbBlockGuard, MclkError> {
    #[cfg_attr(not(test), expect(unused_variables))]
    let r1620 = rd(io, HOST_PAUSE_1620)?;
    #[cfg_attr(not(test), expect(unused_variables))]
    let r26f0 = rd(io, HOST_PAUSE_26F0)?;
    let r62c000 = io
        .read32(DISP_FB_LOCK)
        .map_err(|status| MclkError::Register {
            offset: DISP_FB_LOCK,
            status,
        })?;

    // Host CPU must NOT clear HOST_PAUSE_1620/26F0 or assert PMU_OUTPUT_SET
    // FB_PAUSE over PCIe: those registers pause host/BAR access and stall
    // PCIe completions when driven outside PMU Falcon microcode. At
    // adapter_start time SDDM is stopped and zero channels exist, so only
    // the display ISO FB lock is held across the self-refresh window.
    if r62c000 != 0 && !is_bus_error(r62c000) {
        wr(io, DISP_FB_LOCK, 0x0f0f_0000)?;
    }
    Ok(FbBlockGuard {
        #[cfg(test)]
        r1620,
        #[cfg(test)]
        r26f0,
        r62c000,
        fb_pause_acked: false,
    })
}

#[inline(never)]
fn fb_unblock(
    io: &mut impl RegisterIo,
    guard: FbBlockGuard,
    _delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    if guard.r62c000 != 0 && !is_bus_error(guard.r62c000) {
        wr(io, DISP_FB_LOCK, guard.r62c000)?;
    }
    Ok(())
}

#[inline(never)]
fn ram_train(
    io: &mut impl RegisterIo,
    mask: u32,
    data: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    mask_wr(io, FBIO_TRAIN_910, mask, data)?;
    mask_wr(io, FBIO_TRAIN_914, mask, data)?;
    if data & 0x8000_0000 != 0 {
        poll_eq(io, FBIO_TRAIN_STATUS0, 0x0f, 0, TRAIN_WAIT_US, delay_us)?;
        poll_eq(io, FBIO_TRAIN_STATUS1, 0x0f, 0, TRAIN_WAIT_US, delay_us)?;
    }
    Ok(())
}

#[inline(never)]
fn enter_self_refresh(
    io: &mut impl RegisterIo,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    wr(io, FBPA_REFCTRL, 0)?;
    delay_us(2);
    wr(io, FBPA_REFRESH, 1)?;
    delay_us(2);
    mask_wr(io, FBPA_CFG0, 0x8000_0000, 0x8000_0000)?;
    wr(io, FBPA_PRECHARGE, 1)?;
    mask_wr(io, FBPA_CFG0, 0x8000_0000, 0)?;
    wr(io, FBPA_SELF_REF, 0x0000_0061)?;
    wr(io, FBPA_SELF_REF, 0xc000_007f)?;
    delay_us(2);
    Ok(())
}

#[inline(never)]
fn exit_self_refresh(
    io: &mut impl RegisterIo,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    wr(io, FBPA_SELF_REF, 0x4000_007e)?;
    delay_us(2);
    wr(io, FBPA_PRECHARGE, 1)?;
    wr(io, FBPA_REFRESH, 1)?;
    wr(io, FBPA_REFCTRL, 0x8000_0000)?;
    Ok(())
}

#[inline(never)]
fn issue_nop(io: &mut impl RegisterIo, delay_us: &mut impl FnMut(u32)) -> Result<(), MclkError> {
    mask_wr(io, FBPA_CFG0, 0x8000_0000, 0x8000_0000)?;
    wr(io, FBPA_NOP, 1)?;
    mask_wr(io, FBPA_CFG0, 0x8000_0000, 0)?;
    delay_us(2);
    Ok(())
}

#[inline(never)]
fn init_k2200_fbpa_tables(io: &mut impl RegisterIo) -> Result<(), MclkError> {
    let old_65c = rd(io, FBIO_SHADOW_SEL)? & 0xf0;
    for &(mode, tbl) in &[(1u32, &MODE1_SHADOW), (2u32, &MODE2_SHADOW)] {
        mask_wr(io, FBIO_SHADOW_SEL, 0xf0, mode << 4)?;
        for &(reg, val) in tbl {
            wr(io, reg, val)?;
        }
    }
    mask_wr(io, FBIO_SHADOW_SEL, 0xf0, old_65c)?;
    mask_wr(io, 0x10_f584, 0x1100_0000, 0)?;
    wr(io, 0x10_ecc0, 0xffff_ffff)?;
    mask_wr(io, 0x10_f160, 0x10, 0x10)?;

    for i in 0..48usize {
        let t = u32::from(RAW_6[i % 6]);
        let pat = REMAP_M0209_7[i % 12];
        for j in [0u32, 4u32] {
            wr(io, 0x10_f968 + j, (i as u32) << 8)?;
            wr(io, 0x10_f920 + j, (t << 4) | t)?;
            wr(io, 0x10_f918 + j, pat)?;
            wr(io, 0x10_f920 + j, 0x100 | (t << 4) | t)?;
            wr(io, 0x10_f918 + j, pat)?;
        }
    }
    for j in [0u32, 4u32] {
        for i in 0..256usize {
            wr(io, 0x10_f968 + j, i as u32)?;
            wr(
                io,
                0x10_f900 + j,
                REMAP_M0209_7[usize::from(IDX_TYPE04[i % 95])],
            )?;
        }
    }
    Ok(())
}

#[inline(never)]
fn capture_p8_into(io: &mut impl RegisterIo, out: &mut SavedK2200Mclk) -> Result<(), MclkError> {
    out.fb_pause_acked = false;
    let mut i = 0;
    while i < P0_TIMINGS.len() {
        out.timings[i] = rd(io, P0_TIMINGS[i].0)?;
        i += 1;
    }
    out.arb_400 = rd(io, FBPA_ARB_400)?;
    out.arb_410 = rd(io, FBPA_ARB_410)?;
    out.arb_420 = rd(io, FBPA_ARB_420)?;
    out.arb_440 = rd(io, FBPA_ARB_440)?;
    out.arb_444 = rd(io, FBPA_ARB_444)?;
    out.arb_468 = rd(io, FBPA_ARB_468)?;
    out.ref_coeff = rd(io, REFMPLL_COEFF)?;
    out.ref_ssd0 = rd(io, REFMPLL_SSD0)?;
    out.ref_ssd1 = rd(io, REFMPLL_SSD1)?;
    out.dram_coeff = rd(io, DRAMPLL_COEFF)?;
    out.r10f250 = rd(io, FBPA_TIMING11)?;
    out.r10f610 = rd(io, FBIO_BYTE_610)?;
    out.r10f614 = rd(io, FBIO_BYTE_614)?;
    out.r10f698 = rd(io, FBIO_DELAY_698)?;
    out.r10f69c = rd(io, FBIO_DELAY_69C)?;
    out.r10f808 = rd(io, FBIO_CFG1)?;
    out.r10f870 = rd(io, FBIO_CFG_870)?;
    out.r100778 = rd(io, LTC_CFG_778)?;
    out.r10f978 = rd(io, FBIO_TRAIN_978)?;
    out.mr0 = rd(io, FBPA_MR0)?;
    out.mr1 = rd(io, FBPA_MR1)?;
    out.mr3 = rd(io, FBPA_MR3)?;
    out.mr5 = rd(io, FBPA_MR5)?;
    out.mr6 = rd(io, FBPA_MR6)?;
    out.mr7 = rd(io, FBPA_MR7)?;
    out.mr8 = rd(io, FBPA_MR8)?;
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MclkStageDiag {
    pub fb_pause_acked: bool,
    pub pmu_out_during: u32,
    pub r1620: u32,
    pub r26f0: u32,
    pub r10f200_during: u32,
    pub r1373f4: u32,
}

/// Executes a single reversible phase of the K2200 MCLK transition for diagnostics:
/// - `stage == 1`: preflight + `init_k2200_fbpa_tables` only
/// - `stage == 2`: stage 1 + `fb_block` / sample `PMU_OUTPUT` & `FBPA_CFG0` / `fb_unblock`
/// - `stage == 3`: stage 2 + `enter_self_refresh` / `exit_self_refresh` / `fb_unblock`
#[cfg(test)]
#[inline(never)]
pub fn probe_gm107_k2200_mclk_stage(
    io: &mut impl RegisterIo,
    pci_device: u16,
    stage: u32,
    mut delay_us: impl FnMut(u32),
) -> Result<MclkStageDiag, MclkError> {
    if pci_device != K2200_PCI_DEVICE {
        return Err(MclkError::UnsupportedBoard);
    }
    if !(1..=3).contains(&stage) {
        return Err(MclkError::InvalidTarget);
    }
    let boot0 = rd(io, BOOT0)?;
    if (boot0 >> 20) & 0x1ff != GM107_BOOT0_CHIP {
        return Err(MclkError::UnsupportedBoard);
    }
    let strap = (rd(io, CRYSTAL_STRAP)? >> 2) & 0xf;
    if strap != K2200_RAMCFG_STRAP {
        return Err(MclkError::UnsupportedBoard);
    }
    let parts = rd(io, FUSE_FBPA_PARTS)?;
    if parts != 2 {
        return Err(MclkError::UnsupportedBoard);
    }
    let r1373f4 = rd(io, MCLK_SRC_SEL)?;
    if (r1373f4 & 0xf) != 1 {
        return Err(MclkError::UnexpectedState {
            offset: MCLK_SRC_SEL,
            value: r1373f4,
        });
    }

    init_k2200_fbpa_tables(io)?;
    if stage == 1 {
        return Ok(MclkStageDiag {
            fb_pause_acked: false,
            pmu_out_during: rd(io, PMU_OUTPUT)?,
            r1620: rd(io, HOST_PAUSE_1620)?,
            r26f0: rd(io, HOST_PAUSE_26F0)?,
            r10f200_during: rd(io, FBPA_CFG0)?,
            r1373f4,
        });
    }

    let block = fb_block(io, &mut delay_us)?;
    let mut diag = MclkStageDiag {
        fb_pause_acked: block.fb_pause_acked,
        pmu_out_during: 0,
        r1620: block.r1620,
        r26f0: block.r26f0,
        r10f200_during: 0,
        r1373f4,
    };

    let mut in_self_refresh = false;
    let body = (|| -> Result<(), MclkError> {
        diag.pmu_out_during = rd(io, PMU_OUTPUT)?;
        diag.r10f200_during = rd(io, FBPA_CFG0)?;
        if stage == 3 {
            enter_self_refresh(io, &mut delay_us)?;
            in_self_refresh = true;
            delay_us(2);
            exit_self_refresh(io, &mut delay_us)?;
            in_self_refresh = false;
        }
        Ok(())
    })();

    if body.is_err() && in_self_refresh {
        let _ = exit_self_refresh(io, &mut delay_us);
    }
    let unblock_res = fb_unblock(io, block, &mut delay_us);
    body?;
    unblock_res?;
    Ok(diag)
}

/// Switches a Quadro K2200 (`10de:13ba`, `10de:1097`, strap 4) from idle P8 (`405 MHz`,
/// `ReferencePll`) to cascaded P0 GDDR5 MCLK (`2505.6 MHz` at `STOCK_P0`).
#[inline(never)]
pub fn boost_gm107_k2200_mclk(
    io: &mut impl RegisterIo,
    pci_device: u16,
    subsystem_id: u32,
    target: Gm107MclkTarget,
    saved: &mut SavedK2200Mclk,
    mut delay_us: impl FnMut(u32),
) -> Result<(), MclkError> {
    if pci_device != K2200_PCI_DEVICE || subsystem_id != K2200_SUBSYSTEM_ID {
        return Err(MclkError::UnsupportedBoard);
    }
    if !target.is_valid() {
        return Err(MclkError::InvalidTarget);
    }
    let boot0 = rd(io, BOOT0)?;
    if (boot0 >> 20) & 0x1ff != GM107_BOOT0_CHIP {
        return Err(MclkError::UnsupportedBoard);
    }
    let strap = (rd(io, CRYSTAL_STRAP)? >> 2) & 0xf;
    if strap != K2200_RAMCFG_STRAP {
        return Err(MclkError::UnsupportedBoard);
    }
    let parts = rd(io, FUSE_FBPA_PARTS)?;
    if parts != 2 {
        return Err(MclkError::UnsupportedBoard);
    }
    let src_sel = rd(io, MCLK_SRC_SEL)?;
    if (src_sel & 0xf) != 1 {
        return Err(MclkError::UnexpectedState {
            offset: MCLK_SRC_SEL,
            value: src_sel,
        });
    }

    capture_p8_into(io, saved)?;
    init_k2200_fbpa_tables(io)?;
    mask_wr(io, FBIO_CFG1, 0x4000_0000, 0x4000_0000)?;

    let block = fb_block(io, &mut delay_us)?;
    saved.fb_pause_acked = block.fb_pause_acked;

    let mut in_self_refresh = false;
    let body = (|| -> Result<(), MclkError> {
        mask_wr(io, FBPA_MR1, 0x03c, 0x024)?;
        mask_wr(io, FBPA_CFG0, 0x0000_0800, 0)?;
        ram_train(io, 0x0102_0000, 0x000c_0000, &mut delay_us)?;
        enter_self_refresh(io, &mut delay_us)?;
        in_self_refresh = true;

        wr(io, FBIO_DELAY_698, 0)?;
        wr(io, FBIO_DELAY_69C, 0)?;
        mask_wr(io, FBIO_CFG2, 0x800f_07e3, 0x800b_0780)?;
        mask_wr(io, REFMPLL_SYNC, 0x0001_0000, 0)?;

        // Pre-PLL transition 1 -> 2.
        mask_wr(io, FBIO_SPARE_800, 0x4, 0)?;
        mask_wr(io, MCLK_MODE_SEL, 0, 0x2)?;
        mask_wr(io, FBIO_CFG4, 0x0080_0001, 0x0040_8010)?;

        // Prepare MCLK source-select mux (0x1373f4) for transition from ReferencePll to DRAMPLL.
        wr(io, MCLK_SRC_SEL, 0x0001_0011)?;
        wr(io, MCLK_SRC_SEL, 0x0001_0010)?;
        wr(io, MCLK_SRC_SEL, 0x0001_0000)?;

        mask_wr(io, DRAMPLL_CFG, 1, 0)?;
        mask_wr(io, REFMPLL_CFG, 1, 0)?;
        wr(io, MCLK_REF_SRC, 0)?;
        mask_wr(io, REFMPLL_SSD0, 0xffff_0000, K2200_P0_REF_SSD0_HI)?;
        wr(io, REFMPLL_SSD1, K2200_P0_REF_SSD1)?;
        wr(
            io,
            REFMPLL_COEFF,
            0x000f_0001 | (u32::from(target.ref_n1) << 8),
        )?;
        wr(io, REFMPLL_MODE, 0x0000_0100)?;
        mask_wr(io, REFMPLL_CFG2, 0x0008_0000, 0x0008_0000)?;
        mask_wr(io, REFMPLL_CFG, 1, 1)?;
        poll_eq(
            io,
            MCLK_PLL_LOCK,
            PLL_LOCK_REF,
            PLL_LOCK_REF,
            PLL_LOCK_WAIT_US,
            &mut delay_us,
        )?;
        wr(io, REFMPLL_MODE, 0x0000_0300)?;
        mask_wr(io, REFMPLL_CFG2, 0x0008_0000, 0)?;

        wr(io, MCLK_SRC_SEL, 0x0000_0000)?;
        mask_wr(io, DRAMPLL_CFG, 0x8000_0000, 0x8000_0000)?;
        mask_wr(io, DRAMPLL_CFG, 1, 0)?;
        wr(
            io,
            DRAMPLL_COEFF,
            0x0001_0001 | (u32::from(target.dram_n2) << 8),
        )?;
        mask_wr(io, DRAMPLL_CFG, 1, 1)?;
        poll_eq(
            io,
            MCLK_PLL_LOCK,
            PLL_LOCK_DRAM,
            PLL_LOCK_DRAM,
            PLL_LOCK_WAIT_US,
            &mut delay_us,
        )?;
        mask_wr(io, MCLK_SRC_SEL, 0, 0x0000_1100)?;
        mask_wr(io, MCLK_SRC_SEL, 0, 0x0000_0010)?;

        // Latch final DRAMPLL MCLK source-select mux state (0x1373f4).
        mask_wr(io, MCLK_DIV, 0x0003_0000, 0x0003_0000)?;
        mask_wr(io, MCLK_MODE_SEL, 0x1, 0)?;
        mask_wr(io, MCLK_SRC_SEL, 0x3, 0x2)?;
        mask_wr(io, MCLK_SRC_SEL, 0x1100, 0)?;
        mask_wr(io, FBIO_SPARE_800, 0x30, 0)?;

        // Post-PLL transition 1 -> 2.
        mask_wr(io, FBIO_CFG1, 0, 0x0008_0000)?;
        mask_wr(io, FBPA_CFG0, 0x0080_8000, 0x0080_0000)?;

        // P0 PHY & FBPA timings.
        wr(io, FBIO_SHADOW_SEL, 0x22)?;
        wr(io, FBIO_DELAY_6B8, 0x0101_0101)?;
        wr(io, FBIO_DELAY_6BC, 0x0101_0101)?;
        mask_wr(io, FBIO_CFG0, 0x80, 0x80)?;
        mask_wr(io, FBIO_CFG2, 0x0007_0000, 0x3700_6000)?;
        mask_wr(io, FBPA_CFG0, 0x1000, 0x1000)?;
        mask_wr(io, FBIO_CFG3, 0x0010_0000, 0)?;
        mask_wr(io, FBIO_CFG4, 0x7000, 0x2000)?;

        for &(reg, val) in &P0_TIMINGS {
            wr(io, reg, val)?;
        }
        mask_wr(io, FBIO_BYTE_614, 0x7000_0000, 0x6000_0000)?;
        mask_wr(io, FBIO_BYTE_610, 0x7000_0000, 0x6000_0000)?;
        mask_wr(io, FBIO_CFG1, 0x33f0_0000, 0x32a0_0000)?;
        wr(io, FBIO_CFG_870, 0)?;
        mask_wr(io, LTC_CFG_778, 0x700, 0x600)?;
        mask_wr(io, FBPA_TIMING11, 0x3f0, 0x0c0)?;

        exit_self_refresh(io, &mut delay_us)?;
        in_self_refresh = false;

        // Pre-MR training (ramcfg_11_08_10 == 1).
        ram_train(io, 0xbc0e_0000, 0xa401_0000, &mut delay_us)?;
        delay_us(2);

        // GDDR5 mode registers (MR3, MR0, MR8, MR1, MR5, MR6, MR7).
        mask_wr(io, FBPA_MR3, 0xfff, 0x201)?;
        wr(io, FBPA_MR0, 0x0000_0f6d)?;
        mask_wr(io, FBPA_MR8, 0xfff, 0)?;
        delay_us(2);
        mask_wr(io, FBPA_MR1, 0xfff, 0x024)?;
        mask_wr(io, FBPA_MR5, 0xfff, 0x001)?;
        mask_wr(io, FBPA_MR6, 0xfff, 0x008)?;
        mask_wr(io, FBPA_MR7, 0xfff, 0x100)?;

        issue_nop(io, &mut delay_us)?;

        // Main GDDR5 link training.
        mask_wr(io, FBIO_TRAIN_978, 0x0004_6144, 0x0004_000f)?;
        ram_train(io, 0xbc0f_0000, 0xa40e_0000, &mut delay_us)?;
        delay_us(2);
        mask_wr(io, FBIO_SPARE_800, 0x4, 0x4)?;
        ram_train(io, 0x8002_0000, 0x0100_0000, &mut delay_us)?;
        Ok(())
    })();

    if body.is_err() && in_self_refresh {
        if let Ok(cur_sel) = rd(io, MCLK_SRC_SEL) {
            if (cur_sel & 0xf) != 1 {
                let _ = mask_wr(io, DRAMPLL_CFG, 1, 0);
                let _ = mask_wr(io, REFMPLL_CFG, 1, 0);
                let _ = wr(io, MCLK_REF_SRC, 0);
                let _ = wr(io, REFMPLL_SSD0, saved.ref_ssd0);
                let _ = wr(io, REFMPLL_SSD1, saved.ref_ssd1);
                let _ = wr(io, REFMPLL_COEFF, saved.ref_coeff);
                let _ = wr(io, REFMPLL_MODE, 0x0000_0100);
                let _ = mask_wr(io, REFMPLL_CFG2, 0x0008_0000, 0x0008_0000);
                let _ = mask_wr(io, REFMPLL_CFG, 1, 1);
                let _ = poll_eq(
                    io,
                    MCLK_PLL_LOCK,
                    PLL_LOCK_REF,
                    PLL_LOCK_REF,
                    PLL_LOCK_WAIT_US,
                    &mut delay_us,
                );
                let _ = wr(io, REFMPLL_MODE, 0x0000_0300);
                let _ = mask_wr(io, REFMPLL_CFG2, 0x0008_0000, 0);
                let _ = wr(io, MCLK_SRC_SEL, 0x0000_1111);
            }
        }
        let _ = exit_self_refresh(io, &mut delay_us);
    }
    let unblock_res = fb_unblock(io, block, &mut delay_us);
    body?;
    unblock_res?;

    mask_wr(io, FBPA_CFG0, 0x800, 0x800)?;
    for &(reg, val) in &P0_ARBITER {
        wr(io, reg, val)?;
    }
    Ok(())
}

/// Restores a Quadro K2200 from cascaded P0 GDDR5 MCLK back to its captured P8 state.
#[inline(never)]
pub fn restore_gm107_k2200_mclk(
    io: &mut impl RegisterIo,
    saved: &SavedK2200Mclk,
    mut delay_us: impl FnMut(u32),
) -> Result<(), MclkError> {
    wr(io, FBPA_ARB_400, saved.arb_400)?;
    wr(io, FBPA_ARB_410, saved.arb_410)?;
    wr(io, FBPA_ARB_420, saved.arb_420)?;
    wr(io, FBPA_ARB_440, saved.arb_440)?;
    wr(io, FBPA_ARB_444, saved.arb_444)?;
    wr(io, FBPA_ARB_468, saved.arb_468)?;

    let block = fb_block(io, &mut delay_us)?;

    let body = (|| -> Result<(), MclkError> {
        mask_wr(io, FBPA_CFG0, 0x800, 0)?;
        ram_train(io, 0x0102_0000, 0x000c_0000, &mut delay_us)?;
        enter_self_refresh(io, &mut delay_us)?;

        wr(io, FBIO_DELAY_698, 0)?;
        wr(io, FBIO_DELAY_69C, 0)?;
        mask_wr(io, FBIO_CFG2, 0xb70f_07e0, 0x0003_07e0)?;

        // Pre-PLL transition 2 -> 1.
        mask_wr(io, FBIO_CFG1, 0x0008_0000, 0)?;
        mask_wr(io, FBPA_CFG0, 0x1800_8000, 0x0000_8000)?;
        mask_wr(io, FBIO_SPARE_800, 0, 0x4)?;
        mask_wr(io, FBIO_CFG4, 0x8000, 0x0104_0010)?;
        mask_wr(io, FBIO_CFG4, 0x0100_0000, 0)?;

        // Prepare MCLK source-select mux (0x1373f4) for transition from DRAMPLL back to ReferencePll.
        mask_wr(io, MCLK_SRC_SEL, 0, 0x1100)?;
        mask_wr(io, MCLK_SRC_SEL, 0, 0x10)?;
        mask_wr(io, MCLK_SRC_SEL, 0x3, 0)?;
        mask_wr(io, MCLK_SRC_SEL, 0x10, 0)?;

        mask_wr(io, DRAMPLL_CFG, 1, 0)?;
        mask_wr(io, REFMPLL_CFG, 1, 0)?;
        wr(io, MCLK_REF_SRC, 0)?;
        wr(io, REFMPLL_SSD0, saved.ref_ssd0)?;
        wr(io, REFMPLL_SSD1, saved.ref_ssd1)?;
        wr(io, REFMPLL_COEFF, saved.ref_coeff)?;
        wr(io, DRAMPLL_COEFF, saved.dram_coeff)?;
        wr(io, REFMPLL_MODE, 0x0000_0100)?;
        mask_wr(io, REFMPLL_CFG2, 0x0008_0000, 0x0008_0000)?;
        mask_wr(io, REFMPLL_CFG, 1, 1)?;
        poll_eq(
            io,
            MCLK_PLL_LOCK,
            PLL_LOCK_REF,
            PLL_LOCK_REF,
            PLL_LOCK_WAIT_US,
            &mut delay_us,
        )?;
        wr(io, REFMPLL_MODE, 0x0000_0300)?;
        mask_wr(io, REFMPLL_CFG2, 0x0008_0000, 0)?;

        mask_wr(io, MCLK_SRC_SEL, 0, 0x0001_0100)?;
        mask_wr(io, MCLK_SRC_SEL, 0, 0x10)?;

        mask_wr(io, MCLK_MODE_SEL, 0x2, 0x1)?;

        // Latch final ReferencePll MCLK source-select mux state (0x1373f4).
        mask_wr(io, MCLK_DIV, 0x0003_0000, 0x0001_0000)?;
        mask_wr(io, MCLK_MODE_SEL, 0x2, 0)?;
        mask_wr(io, MCLK_SRC_SEL, 0x3, 0x1)?;
        mask_wr(io, MCLK_SRC_SEL, 0x0001_0000, 0)?;
        mask_wr(io, FBIO_SPARE_800, 0x30, 0)?;

        mask_wr(io, FBIO_CFG4, 0x00c0_0000, 0x0024_0001)?;

        // Restore P8 PHY & FBPA timings.
        wr(io, FBIO_SHADOW_SEL, 0)?;
        wr(io, FBIO_DELAY_698, saved.r10f698)?;
        wr(io, FBIO_DELAY_69C, saved.r10f69c)?;
        mask_wr(io, FBIO_CFG0, 0x80, 0)?;
        mask_wr(io, FBIO_CFG2, 0x0007_0000, 0x0000_6003)?;
        mask_wr(io, FBIO_CFG3, 0x0010_0000, 0x0010_0000)?;
        mask_wr(io, FBIO_CFG4, 0x7000, 0x4000)?;

        let mut i = 0;
        while i < P0_TIMINGS.len() {
            wr(io, P0_TIMINGS[i].0, saved.timings[i])?;
            i += 1;
        }
        wr(io, FBIO_BYTE_610, saved.r10f610)?;
        wr(io, FBIO_BYTE_614, saved.r10f614)?;
        wr(io, FBIO_CFG1, saved.r10f808)?;
        wr(io, FBIO_CFG_870, saved.r10f870)?;
        wr(io, LTC_CFG_778, saved.r100778)?;
        wr(io, FBPA_TIMING11, saved.r10f250)?;

        exit_self_refresh(io, &mut delay_us)?;

        mask_wr(io, FBPA_MR3, 0xfff, saved.mr3 & 0xfff)?;
        wr(io, FBPA_MR0, saved.mr0)?;
        mask_wr(io, FBPA_MR8, 0xfff, saved.mr8 & 0xfff)?;
        delay_us(2);
        mask_wr(io, FBPA_MR1, 0xfff, saved.mr1 & 0xfff)?;
        mask_wr(io, FBPA_MR5, 0xfff, saved.mr5 & 0xfff)?;
        mask_wr(io, FBPA_MR6, 0xfff, saved.mr6 & 0xfff)?;
        mask_wr(io, FBPA_MR7, 0xfff, saved.mr7 & 0xfff)?;

        issue_nop(io, &mut delay_us)?;

        wr(io, FBIO_TRAIN_978, saved.r10f978)?;
        mask_wr(io, FBIO_CFG4, 0, 1)?;
        ram_train(io, 0xbc0f_0000, 0x880a_0000, &mut delay_us)?;
        delay_us(2);
        wr(io, FBIO_TRAIN_910, 0x0802_0000)?;
        wr(io, FBIO_TRAIN_914, 0x0802_0000)?;
        mask_wr(io, FBIO_CFG4, 0x0100_0000, 0x0100_0000)?;
        mask_wr(io, FBIO_CFG4, 0x0100_0000, 0)?;
        Ok(())
    })();

    let unblock_res = fb_unblock(io, block, &mut delay_us);
    body?;
    unblock_res?;

    mask_wr(io, FBPA_CFG0, 0x800, 0x800)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::collections::BTreeMap;

    struct MockK2200 {
        regs: BTreeMap<u32, u32>,
        writes: usize,
    }

    impl MockK2200 {
        fn new_p8() -> Self {
            let init: &[(u32, u32)] = &[
                (BOOT0, 0x1170_00a2),
                (CRYSTAL_STRAP, 0x8040_0092),
                (FUSE_FBPA_PARTS, 2),
                (HOST_PAUSE_1620, 0x0002_aaab),
                (HOST_PAUSE_26F0, 0x0000_0011),
                (PMU_OUTPUT, 0x3fff_fc00),
                (DISP_FB_LOCK, 0x00ff_ffff),
                (DRAMPLL_CFG, 0x9801_0000),
                (DRAMPLL_COEFF, 0x0001_1801),
                (REFMPLL_CFG, 0x2003_0001),
                (REFMPLL_COEFF, 0x0003_2c01),
                (REFMPLL_MODE, 0x0000_0300),
                (REFMPLL_CFG2, 0xf000_0000),
                (REFMPLL_MODE, 0x0000_0300),
                (REFMPLL_SSD0, 0x1000_1009),
                (REFMPLL_SSD1, 0x08cd_1000),
                (REFMPLL_SYNC, 0),
                (MCLK_REF_SRC, 0),
                (MCLK_PLL_LOCK, 0x0003_0001),
                (MCLK_DIV, 0x0001_0000),
                (MCLK_MODE_SEL, 0x0000_0001),
                (MCLK_SRC_SEL, 0x0000_1111),
                (FBPA_SELF_REF, 0x4000_007e),
                (FBPA_CFG0, 0x02cf_9800),
                (FBPA_REFCTRL, 0x8000_7676),
                (FBPA_CONFIG10, 0x0d08_44d4),
                (FBPA_TIMING11, 0x0000_00a2),
                (FBPA_TIMING0, 0x040e_1409),
                (FBPA_TIMING1, 0x2431_028b),
                (FBPA_TIMING2, 0x7704_0311),
                (FBPA_TIMING3, 0x2200_134a),
                (FBPA_TIMING4, 0x4361_001a),
                (FBPA_TIMING5, 0xa6b2_70c2),
                (FBPA_TIMING6, 0x0000_860b),
                (FBPA_TIMING7, 0x0034_bc00),
                (FBPA_TIMING8, 0x0f07_3900),
                (FBPA_TIMING9, 0x0000_0006),
                (FBPA_MR0, 0x0000_0035),
                (FBPA_MR1, 0x0010_0020),
                (FBPA_MR3, 0x0030_0221),
                (FBPA_MR5, 0x0050_0001),
                (FBPA_MR6, 0x0060_0008),
                (FBPA_MR7, 0x0070_0188),
                (FBPA_MR8, 0x0080_0000),
                (FBPA_ARB_400, 0x0000_1707),
                (FBPA_ARB_410, 0x3000_f707),
                (FBPA_ARB_420, 0x0000_0142),
                (FBPA_ARB_440, 0x2244_4f10),
                (FBPA_ARB_444, 0x04cc_001f),
                (FBPA_ARB_468, 0x0000_1005),
                (FBIO_CFG0, 0xfd00_0010),
                (FBIO_BYTE_610, 0x5005_5e77),
                (FBIO_BYTE_614, 0x5005_5e77),
                (FBIO_SHADOW_SEL, 0),
                (FBIO_DELAY_698, 0x0000_0606),
                (FBIO_DELAY_69C, 0x0000_0606),
                (FBIO_DELAY_6B8, 0x0101_0101),
                (FBIO_DELAY_6BC, 0x0101_0101),
                (FBIO_SPARE_800, 0x0000_0004),
                (FBIO_CFG1, 0x4800_0070),
                (FBIO_CFG2, 0x0080_ffe7),
                (FBIO_CFG3, 0x0015_0000),
                (FBIO_CFG4, 0x0027_4011),
                (FBIO_CFG_870, 0x3333_3333),
                (FBIO_TRAIN_910, 0x0802_0000),
                (FBIO_TRAIN_914, 0x0802_0000),
                (FBIO_TRAIN_978, 0x887a_3e0f),
                (FBIO_TRAIN_STATUS0, 0),
                (FBIO_TRAIN_STATUS1, 0),
                (LTC_CFG_778, 0x8000_0555),
                (0x10_f584, 0x0400_4000),
                (0x10_f160, 0x0000_0013),
            ];
            let mut regs = BTreeMap::new();
            for &(k, v) in init {
                regs.insert(k, v);
            }
            Self { regs, writes: 0 }
        }
    }

    impl RegisterIo for MockK2200 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(*self.regs.get(&offset).unwrap_or(&0))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            match offset {
                PMU_OUTPUT_SET => {
                    let cur = *self.regs.get(&PMU_OUTPUT).unwrap_or(&0);
                    self.regs.insert(PMU_OUTPUT, cur | value);
                }
                PMU_OUTPUT_CLR => {
                    let cur = *self.regs.get(&PMU_OUTPUT).unwrap_or(&0);
                    self.regs.insert(PMU_OUTPUT, cur & !value);
                }
                REFMPLL_CFG => {
                    self.regs.insert(offset, value);
                    let lock = *self.regs.get(&MCLK_PLL_LOCK).unwrap_or(&0);
                    let lock = if value & 1 != 0 {
                        lock | PLL_LOCK_REF
                    } else {
                        lock & !PLL_LOCK_REF
                    };
                    self.regs.insert(MCLK_PLL_LOCK, lock);
                }
                DRAMPLL_CFG => {
                    let hw_val = if value & 1 != 0 {
                        value | (1 << 17)
                    } else {
                        value & !(1 << 17)
                    };
                    self.regs.insert(offset, hw_val);
                    let lock = *self.regs.get(&MCLK_PLL_LOCK).unwrap_or(&0);
                    let lock = if value & 1 != 0 {
                        lock | PLL_LOCK_DRAM
                    } else {
                        lock & !PLL_LOCK_DRAM
                    };
                    self.regs.insert(MCLK_PLL_LOCK, lock);
                }
                FBPA_MR0 | FBPA_MR1 | FBPA_MR3 | FBPA_MR5 | FBPA_MR6 | FBPA_MR7 | FBPA_MR8 => {
                    self.regs.insert(offset, value);
                }
                _ => {
                    self.regs.insert(offset, value);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn boost_and_restore_match_k2200_p0_and_p8_exactly() {
        let mut io = MockK2200::new_p8();
        let mut saved = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .expect("boost should succeed");
        assert!(!saved.fb_pause_acked);

        let expected_p0: &[(u32, u32)] = &[
            (MCLK_SRC_SEL, 0x0000_0012),
            (MCLK_MODE_SEL, 0x0000_0002),
            (MCLK_DIV, 0x0003_0000),
            (REFMPLL_COEFF, 0x000f_3901),
            (REFMPLL_MODE, 0x0000_0300),
            (REFMPLL_SSD0, 0x1000_1009),
            (REFMPLL_SSD1, 0x0894_1000),
            (DRAMPLL_COEFF, 0x0001_1801),
            (FBIO_CFG2, 0xb788_ff84),
            (FBIO_CFG1, 0x7aa8_0070),
            (FBIO_CFG3, 0x0005_0000),
            (FBIO_CFG4, 0x0067_a010),
            (FBIO_TRAIN_978, 0x887e_1e0f),
            (FBIO_TRAIN_910, 0x250c_0000),
            (FBIO_TRAIN_914, 0x250c_0000),
            (FBPA_CFG0, 0x02cf_1800),
            (FBIO_SHADOW_SEL, 0x0000_0022),
            (FBIO_CFG_870, 0x0000_0000),
            (FBIO_BYTE_610, 0x6005_5e77),
            (FBIO_BYTE_614, 0x6005_5e77),
            (LTC_CFG_778, 0x8000_0655),
            (FBPA_TIMING11, 0x0000_00c2),
            (FBPA_MR0, 0x0000_0f6d),
            (FBPA_MR1, 0x0010_0024),
            (FBPA_MR3, 0x0030_0201),
            (FBPA_MR7, 0x0070_0100),
            (HOST_PAUSE_1620, 0x0002_aaab),
            (HOST_PAUSE_26F0, 0x0000_0011),
            (DISP_FB_LOCK, 0x00ff_ffff),
        ];
        for &(reg, want) in expected_p0 {
            let got = io.regs[&reg];
            assert_eq!(
                got, want,
                "P0 reg {reg:#08x}: got {got:#010x}, want {want:#010x}"
            );
        }
        for &(reg, want) in &P0_TIMINGS {
            assert_eq!(io.regs[&reg], want, "P0 timing {reg:#08x}");
        }
        for &(reg, want) in &P0_ARBITER {
            assert_eq!(io.regs[&reg], want, "P0 arbiter {reg:#08x}");
        }
        assert_eq!(io.regs[&PMU_OUTPUT] & PMU_FB_PAUSE_BIT, 0);

        let live = crate::gpu::gm107_clock::live_mclk_state(|r| io.regs.get(&r).copied())
            .expect("live_mclk_state should decode P0");
        assert_eq!(live.mclk_khz, 2_505_600);

        restore_gm107_k2200_mclk(&mut io, &saved, |_| {}).expect("restore should succeed");

        let expected_p8: &[(u32, u32)] = &[
            (MCLK_SRC_SEL, 0x0000_1111),
            (MCLK_MODE_SEL, 0x0000_0001),
            (MCLK_DIV, 0x0001_0000),
            (REFMPLL_COEFF, 0x0003_2c01),
            (REFMPLL_SSD0, 0x1000_1009),
            (REFMPLL_SSD1, 0x08cd_1000),
            (DRAMPLL_COEFF, 0x0001_1801),
            (FBIO_CFG2, 0x0080_ffe7),
            (FBIO_CFG1, 0x4800_0070),
            (FBIO_CFG3, 0x0015_0000),
            (FBIO_CFG4, 0x0027_4011),
            (FBIO_CFG_870, 0x3333_3333),
            (FBIO_TRAIN_978, 0x887a_3e0f),
            (FBIO_TRAIN_910, 0x0802_0000),
            (FBIO_TRAIN_914, 0x0802_0000),
            (FBPA_CFG0, 0x02cf_9800),
            (FBIO_SHADOW_SEL, 0x0000_0000),
            (FBIO_BYTE_610, 0x5005_5e77),
            (FBIO_BYTE_614, 0x5005_5e77),
            (LTC_CFG_778, 0x8000_0555),
            (FBPA_TIMING11, 0x0000_00a2),
            (FBPA_MR0, 0x0000_0035),
            (FBPA_MR1, 0x0010_0020),
            (FBPA_MR3, 0x0030_0221),
            (FBPA_MR7, 0x0070_0188),
            (FBPA_ARB_400, 0x0000_1707),
            (FBPA_ARB_410, 0x3000_f707),
            (FBPA_ARB_420, 0x0000_0142),
            (FBPA_ARB_440, 0x2244_4f10),
            (FBPA_ARB_444, 0x04cc_001f),
            (FBPA_ARB_468, 0x0000_1005),
            (HOST_PAUSE_1620, 0x0002_aaab),
            (HOST_PAUSE_26F0, 0x0000_0011),
            (DISP_FB_LOCK, 0x00ff_ffff),
        ];
        for &(reg, want) in expected_p8 {
            let got = io.regs[&reg];
            assert_eq!(
                got, want,
                "P8 reg {reg:#08x}: got {got:#010x}, want {want:#010x}"
            );
        }
        assert_eq!(io.regs[&DRAMPLL_CFG] & 1, 0);
        assert_eq!(io.regs[&PMU_OUTPUT] & PMU_FB_PAUSE_BIT, 0);
    }

    #[test]
    fn preflight_rejects_bad_targets_and_boards_without_writes() {
        let mut io = MockK2200::new_p8();
        let mut saved = SavedK2200Mclk::EMPTY;
        assert_eq!(
            boost_gm107_k2200_mclk(
                &mut io,
                0x1380,
                K2200_SUBSYSTEM_ID,
                Gm107MclkTarget::STOCK_P0,
                &mut saved,
                |_| {}
            ),
            Err(MclkError::UnsupportedBoard)
        );
        assert_eq!(
            boost_gm107_k2200_mclk(
                &mut io,
                K2200_PCI_DEVICE,
                K2200_SUBSYSTEM_ID,
                Gm107MclkTarget {
                    ref_n1: 57,
                    dram_n2: 29
                },
                &mut saved,
                |_| {}
            ),
            Err(MclkError::InvalidTarget)
        );
        assert_eq!(
            boost_gm107_k2200_mclk(
                &mut io,
                K2200_PCI_DEVICE,
                K2200_SUBSYSTEM_ID,
                Gm107MclkTarget {
                    ref_n1: 53,
                    dram_n2: 24
                },
                &mut saved,
                |_| {}
            ),
            Err(MclkError::InvalidTarget)
        );
        io.regs.insert(CRYSTAL_STRAP, 0x8040_008e); // strap 3
        assert_eq!(
            boost_gm107_k2200_mclk(
                &mut io,
                K2200_PCI_DEVICE,
                K2200_SUBSYSTEM_ID,
                Gm107MclkTarget::STOCK_P0,
                &mut saved,
                |_| {}
            ),
            Err(MclkError::UnsupportedBoard)
        );
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn rejects_wrong_subsystem_and_strap_without_writes() {
        for subsys in [0x3751_3842, 0x1097_10df, 0x1098_10de, 0] {
            let mut io = MockK2200::new_p8();
            let mut saved = SavedK2200Mclk::EMPTY;
            let err = boost_gm107_k2200_mclk(
                &mut io,
                K2200_PCI_DEVICE,
                subsys,
                Gm107MclkTarget::STOCK_P0,
                &mut saved,
                |_| {},
            )
            .unwrap_err();
            assert_eq!(err, MclkError::UnsupportedBoard);
            assert_eq!(io.writes, 0, "must not write for subsys {subsys:#x}");
        }
    }

    #[test]
    fn staged_probe_runs_and_unblocks_cleanly() {
        for stage in 1..=3 {
            let mut io = MockK2200::new_p8();
            let diag = probe_gm107_k2200_mclk_stage(&mut io, K2200_PCI_DEVICE, stage, |_| {})
                .expect("stage probe should succeed");
            assert!(!diag.fb_pause_acked);
            assert_eq!(io.regs[&PMU_OUTPUT] & PMU_FB_PAUSE_BIT, 0);
            assert_eq!(io.regs[&HOST_PAUSE_1620], 0x0002_aaab);
            assert_eq!(io.regs[&HOST_PAUSE_26F0], 0x0000_0011);
            assert_eq!(io.regs[&FBPA_SELF_REF], 0x4000_007e);
        }
    }

    #[test]
    fn k2200_mclk_multi_cycle_boost_restore_roundtrip() {
        let mut io = MockK2200::new_p8();
        let mut saved = SavedK2200Mclk::EMPTY;
        for cycle in 0..2 {
            boost_gm107_k2200_mclk(
                &mut io,
                K2200_PCI_DEVICE,
                K2200_SUBSYSTEM_ID,
                Gm107MclkTarget::STOCK_P0,
                &mut saved,
                |_| {},
            )
            .unwrap_or_else(|e| panic!("cycle {cycle} mclk boost failed: {e:?}"));
            assert_eq!(io.regs[&MCLK_SRC_SEL] & 0xf, 2);
            assert_eq!(io.regs[&DRAMPLL_COEFF], 0x0001_1801);
            assert_eq!(io.regs[&REFMPLL_COEFF], 0x000f_3901);

            restore_gm107_k2200_mclk(&mut io, &saved, |_| {})
                .unwrap_or_else(|e| panic!("cycle {cycle} mclk restore failed: {e:?}"));
            assert_eq!(io.regs[&MCLK_SRC_SEL], 0x0000_1111);
            assert_eq!(io.regs[&REFMPLL_COEFF], 0x0003_2c01);
            assert_eq!(io.regs[&DRAMPLL_CFG] & 1, 0);
            assert_eq!(io.regs[&PMU_OUTPUT] & PMU_FB_PAUSE_BIT, 0);
        }
    }
}
