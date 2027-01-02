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
const HELD_LOCK: u32 = 0x0f0f_0000;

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

    /// Only the verified timing-matched `STOCK_P0` operating point (`2505.6 MHz`,
    /// `ref_n1 = 57`, `dram_n2 = 24`) is accepted until per-frequency timing tables exist.
    pub const fn is_valid(self) -> bool {
        self.ref_n1 == Self::STOCK_P0.ref_n1 && self.dram_n2 == Self::STOCK_P0.dram_n2
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MclkCause {
    Register { offset: u32, status: NvStatus },
    Readback { offset: u32, value: u32 },
    Timeout { offset: u32 },
}

impl MclkCause {
    pub const fn offset(&self) -> u32 {
        match *self {
            Self::Register { offset, .. }
            | Self::Readback { offset, .. }
            | Self::Timeout { offset } => offset,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MclkError {
    UnsupportedBoard,
    InvalidTarget,
    UnexpectedState {
        offset: u32,
        value: u32,
    },
    Register {
        offset: u32,
        status: NvStatus,
    },
    Readback {
        offset: u32,
        value: u32,
    },
    Timeout {
        offset: u32,
    },
    /// Transition failed and rollback did not restore a safe clock/memory state;
    /// framebuffer exclusion was intentionally withheld whenever clock or
    /// self-refresh exit could not be confirmed.
    RecoveryFailed {
        cause: MclkCause,
        recovery: MclkCause,
    },
}

impl MclkError {
    pub const fn to_cause(&self) -> Option<MclkCause> {
        match *self {
            Self::Register { offset, status } => Some(MclkCause::Register { offset, status }),
            Self::Readback { offset, value } | Self::UnexpectedState { offset, value } => {
                Some(MclkCause::Readback { offset, value })
            }
            Self::Timeout { offset } => Some(MclkCause::Timeout { offset }),
            Self::RecoveryFailed { cause, .. } => Some(cause),
            Self::UnsupportedBoard | Self::InvalidTarget => None,
        }
    }

    pub const fn recovery_failed(cause: Self, recovery: Self) -> Self {
        let c = match cause.to_cause() {
            Some(v) => v,
            None => MclkCause::Timeout { offset: 0 },
        };
        let r = match recovery {
            Self::RecoveryFailed {
                recovery: inner, ..
            } => inner,
            other => match other.to_cause() {
                Some(v) => v,
                None => MclkCause::Timeout { offset: 0 },
            },
        };
        Self::RecoveryFailed {
            cause: c,
            recovery: r,
        }
    }

    pub const fn is_recovery_failed(&self) -> bool {
        matches!(*self, Self::RecoveryFailed { .. })
    }

    pub const fn to_note_tag(&self) -> u32 {
        match *self {
            Self::UnsupportedBoard => 0x1000_0001,
            Self::InvalidTarget => 0x1000_0002,
            Self::UnexpectedState { offset, .. } => 0x2000_0000 | (offset & 0x00ff_ffff),
            Self::Register { offset, .. } => 0x3000_0000 | (offset & 0x00ff_ffff),
            Self::Readback { offset, .. } => 0x4000_0000 | (offset & 0x00ff_ffff),
            Self::Timeout { offset } => 0x5000_0000 | (offset & 0x00ff_ffff),
            Self::RecoveryFailed { recovery, .. } => {
                0x6000_0000 | (recovery.offset() & 0x00ff_ffff)
            }
        }
    }
}

/// Captured P8 register state needed to return cleanly from P0/OC to idle P8.
#[must_use = "retain this state until MCLK is restored to P8"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedK2200Mclk {
    captured: bool,
    pub fb_pause_acked: bool,
    recovery_pending: bool,
    unlock_retry_only: bool,
    disp_fb_lock: u32,
    arb_400: u32,
    arb_410: u32,
    arb_420: u32,
    arb_440: u32,
    arb_444: u32,
    arb_468: u32,
    dram_cfg: u32,
    dram_coeff: u32,
    ref_cfg: u32,
    ref_cfg2: u32,
    ref_mode: u32,
    ref_sync: u32,
    ref_coeff: u32,
    ref_ssd0: u32,
    ref_ssd1: u32,
    mclk_ref_src: u32,
    mclk_div: u32,
    mclk_mode_sel: u32,
    mclk_src_sel: u32,
    fbpa_cfg0: u32,
    fbpa_refctrl: u32,
    timings: [u32; 11],
    r10f250: u32,
    r10f60c: u32,
    r10f610: u32,
    r10f614: u32,
    r10f65c: u32,
    r10f698: u32,
    r10f69c: u32,
    r10f6b8: u32,
    r10f6bc: u32,
    r10f800: u32,
    r10f808: u32,
    r10f824: u32,
    r10f82c: u32,
    r10f830: u32,
    r10f870: u32,
    r100778: u32,
    r10f910: u32,
    r10f914: u32,
    r10f978: u32,
    mr0: u32,
    mr1: u32,
    mr3: u32,
    mr5: u32,
    mr6: u32,
    mr7: u32,
    mr8: u32,
    r10f584: u32,
    r10ecc0: u32,
    r10f160: u32,
    mode1_shadow: [u32; 8],
    mode2_shadow: [u32; 8],
}

impl SavedK2200Mclk {
    pub const EMPTY: Self = Self {
        captured: false,
        fb_pause_acked: false,
        recovery_pending: false,
        unlock_retry_only: false,
        disp_fb_lock: 0,
        arb_400: 0,
        arb_410: 0,
        arb_420: 0,
        arb_440: 0,
        arb_444: 0,
        arb_468: 0,
        dram_cfg: 0,
        dram_coeff: 0,
        ref_cfg: 0,
        ref_cfg2: 0,
        ref_mode: 0,
        ref_sync: 0,
        ref_coeff: 0,
        ref_ssd0: 0,
        ref_ssd1: 0,
        mclk_ref_src: 0,
        mclk_div: 0,
        mclk_mode_sel: 0,
        mclk_src_sel: 0,
        fbpa_cfg0: 0,
        fbpa_refctrl: 0,
        timings: [0; 11],
        r10f250: 0,
        r10f60c: 0,
        r10f610: 0,
        r10f614: 0,
        r10f65c: 0,
        r10f698: 0,
        r10f69c: 0,
        r10f6b8: 0,
        r10f6bc: 0,
        r10f800: 0,
        r10f808: 0,
        r10f824: 0,
        r10f82c: 0,
        r10f830: 0,
        r10f870: 0,
        r100778: 0,
        r10f910: 0,
        r10f914: 0,
        r10f978: 0,
        mr0: 0,
        mr1: 0,
        mr3: 0,
        mr5: 0,
        mr6: 0,
        mr7: 0,
        mr8: 0,
        r10f584: 0,
        r10ecc0: 0,
        r10f160: 0,
        mode1_shadow: [0; 8],
        mode2_shadow: [0; 8],
    };

    /// Stack-allocated blank snapshot using an opaque `u32` zero so LLVM emits
    /// inline stores instead of a kernel-banned `memset` call.
    #[inline(always)]
    fn empty_on_stack() -> Self {
        let z = core::hint::black_box(0u32);
        Self {
            captured: false,
            fb_pause_acked: false,
            recovery_pending: false,
            unlock_retry_only: false,
            disp_fb_lock: z,
            arb_400: z,
            arb_410: z,
            arb_420: z,
            arb_440: z,
            arb_444: z,
            arb_468: z,
            dram_cfg: z,
            dram_coeff: z,
            ref_cfg: z,
            ref_cfg2: z,
            ref_mode: z,
            ref_sync: z,
            ref_coeff: z,
            ref_ssd0: z,
            ref_ssd1: z,
            mclk_ref_src: z,
            mclk_div: z,
            mclk_mode_sel: z,
            mclk_src_sel: z,
            fbpa_cfg0: z,
            fbpa_refctrl: z,
            timings: [z; 11],
            r10f250: z,
            r10f60c: z,
            r10f610: z,
            r10f614: z,
            r10f65c: z,
            r10f698: z,
            r10f69c: z,
            r10f6b8: z,
            r10f6bc: z,
            r10f800: z,
            r10f808: z,
            r10f824: z,
            r10f82c: z,
            r10f830: z,
            r10f870: z,
            r100778: z,
            r10f910: z,
            r10f914: z,
            r10f978: z,
            mr0: z,
            mr1: z,
            mr3: z,
            mr5: z,
            mr6: z,
            mr7: z,
            mr8: z,
            r10f584: z,
            r10ecc0: z,
            r10f160: z,
            mode1_shadow: [z; 8],
            mode2_shadow: [z; 8],
        }
    }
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
    fallback_lock: u32,
    _delay_us: &mut impl FnMut(u32),
) -> Result<FbBlockGuard, MclkError> {
    #[cfg_attr(not(test), expect(unused_variables))]
    let r1620 = rd(io, HOST_PAUSE_1620)?;
    #[cfg_attr(not(test), expect(unused_variables))]
    let r26f0 = rd(io, HOST_PAUSE_26F0)?;
    let raw_lock = rd(io, DISP_FB_LOCK)?;
    let r62c000 = if raw_lock == HELD_LOCK && fallback_lock != 0 && fallback_lock != HELD_LOCK {
        fallback_lock
    } else {
        raw_lock
    };

    // stock divergence SD-3027: host CPU must NOT clear HOST_PAUSE_1620/26F0 or
    // assert PMU_OUTPUT_SET FB_PAUSE over PCIe because those registers pause
    // host/BAR completions when driven outside PMU Falcon microcode. At
    // adapter_start time SDDM is stopped and zero channels exist, so only the
    // display ISO FB lock is held across the self-refresh window (skipped on
    // headless boots where `DISP_FB_LOCK == 0`).
    if r62c000 != 0 && !is_bus_error(r62c000) {
        wr(io, DISP_FB_LOCK, HELD_LOCK)?;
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

fn record_first_err(slot: &mut Option<MclkError>, err: MclkError) {
    if slot.is_none() {
        *slot = Some(err);
    }
}

#[inline(never)]
fn enter_self_refresh(
    io: &mut impl RegisterIo,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    let orig_refctrl = rd(io, FBPA_REFCTRL)?;
    let restore_refctrl = if orig_refctrl != 0 {
        orig_refctrl
    } else {
        0x8000_0000
    };
    let mut refctrl_cleared = false;
    let mut cfg0_bit31_prev: Option<u32> = None;
    let mut self_ref_touched = false;

    let res = (|| -> Result<(), MclkError> {
        wr(io, FBPA_REFCTRL, 0)?;
        refctrl_cleared = true;
        delay_us(2);
        wr(io, FBPA_REFRESH, 1)?;
        delay_us(2);
        let prev_cfg0 = mask_wr(io, FBPA_CFG0, 0x8000_0000, 0x8000_0000)?;
        cfg0_bit31_prev = Some(prev_cfg0 & 0x8000_0000);
        wr(io, FBPA_PRECHARGE, 1)?;
        mask_wr(io, FBPA_CFG0, 0x8000_0000, 0)?;
        cfg0_bit31_prev = None;
        wr(io, FBPA_SELF_REF, 0x0000_0061)?;
        self_ref_touched = true;
        wr(io, FBPA_SELF_REF, 0xc000_007f)?;
        delay_us(2);
        Ok(())
    })();

    if let Err(cause) = res {
        let mut first_rec_err = None;
        if let Some(prev_bit31) = cfg0_bit31_prev {
            if let Err(e) = mask_wr(io, FBPA_CFG0, 0x8000_0000, prev_bit31) {
                record_first_err(&mut first_rec_err, e);
            }
        }
        if self_ref_touched {
            if let Err(e) = exit_self_refresh(io, restore_refctrl, delay_us) {
                record_first_err(&mut first_rec_err, e);
            }
        } else if refctrl_cleared {
            if let Err(e) = wr(io, FBPA_REFCTRL, restore_refctrl) {
                record_first_err(&mut first_rec_err, e);
            }
        }
        if let Some(rec_err) = first_rec_err {
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }
    Ok(())
}

/// Exits self-refresh. On error, the returned bool is `true` only if the
/// initial `FBPA_SELF_REF` write failed before leaving self-refresh.
#[inline(never)]
fn exit_self_refresh_tracked(
    io: &mut impl RegisterIo,
    refctrl: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), (MclkError, bool)> {
    let target_refctrl = if refctrl != 0 { refctrl } else { 0x8000_0000 };
    if let Err(e) = wr(io, FBPA_SELF_REF, 0x4000_007e) {
        return Err((e, true));
    }
    delay_us(2);
    if let Err(e) = wr(io, FBPA_PRECHARGE, 1) {
        return Err((e, false));
    }
    if let Err(e) = wr(io, FBPA_REFRESH, 1) {
        return Err((e, false));
    }
    if let Err(e) = wr(io, FBPA_REFCTRL, target_refctrl) {
        return Err((e, false));
    }
    Ok(())
}

#[inline(never)]
fn exit_self_refresh(
    io: &mut impl RegisterIo,
    refctrl: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    exit_self_refresh_tracked(io, refctrl, delay_us).map_err(|(e, _)| e)
}

#[inline(never)]
fn issue_nop(io: &mut impl RegisterIo, delay_us: &mut impl FnMut(u32)) -> Result<(), MclkError> {
    let prev_bit31 = mask_wr(io, FBPA_CFG0, 0x8000_0000, 0x8000_0000)? & 0x8000_0000;
    if let Err(cause) = wr(io, FBPA_NOP, 1) {
        if let Err(rec_err) = mask_wr(io, FBPA_CFG0, 0x8000_0000, prev_bit31) {
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }
    mask_wr(io, FBPA_CFG0, 0x8000_0000, prev_bit31)?;
    delay_us(2);
    Ok(())
}

#[inline(never)]
fn program_and_lock_refmpll(
    io: &mut impl RegisterIo,
    mclk_ref_src: u32,
    ssd0: u32,
    ssd1: u32,
    coeff: u32,
    mode_after: u32,
    cfg2_after: u32,
    dram_coeff: Option<u32>,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    mask_wr(io, REFMPLL_CFG, 1, 0)?;
    wr(io, MCLK_REF_SRC, mclk_ref_src)?;
    wr(io, REFMPLL_SSD0, ssd0)?;
    wr(io, REFMPLL_SSD1, ssd1)?;
    wr(io, REFMPLL_COEFF, coeff)?;
    if let Some(dc) = dram_coeff {
        wr(io, DRAMPLL_COEFF, dc)?;
    }
    wr(io, REFMPLL_MODE, 0x0000_0100)?;
    mask_wr(io, REFMPLL_CFG2, 0x0008_0000, 0x0008_0000)?;
    mask_wr(io, REFMPLL_CFG, 1, 1)?;
    // Stop immediately on lock failure: never select an unlocked clock, exit
    // self-refresh, or release framebuffer exclusion.
    poll_eq(
        io,
        MCLK_PLL_LOCK,
        PLL_LOCK_REF,
        PLL_LOCK_REF,
        PLL_LOCK_WAIT_US,
        delay_us,
    )?;
    wr(io, REFMPLL_MODE, mode_after)?;
    wr(io, REFMPLL_CFG2, cfg2_after)?;
    Ok(())
}

fn arb_entries(state: &SavedK2200Mclk) -> [(u32, u32); 6] {
    [
        (FBPA_ARB_400, state.arb_400),
        (FBPA_ARB_410, state.arb_410),
        (FBPA_ARB_420, state.arb_420),
        (FBPA_ARB_440, state.arb_440),
        (FBPA_ARB_444, state.arb_444),
        (FBPA_ARB_468, state.arb_468),
    ]
}

#[inline(never)]
fn restore_k2200_fbpa_tables_partial(
    io: &mut impl RegisterIo,
    saved: &SavedK2200Mclk,
    bank1: bool,
    bank2: bool,
    f584: bool,
    ecc0: bool,
    f160: bool,
) -> Result<(), MclkError> {
    let mut first_err = None;
    if bank1 || bank2 {
        let mut selector_changed = false;
        let bank_res = (|| -> Result<(), MclkError> {
            for (enabled, mode, tbl, vals) in [
                (bank1, 1u32, &MODE1_SHADOW, &saved.mode1_shadow),
                (bank2, 2u32, &MODE2_SHADOW, &saved.mode2_shadow),
            ] {
                if !enabled {
                    continue;
                }
                let cur = rd(io, FBIO_SHADOW_SEL)?;
                wr(io, FBIO_SHADOW_SEL, (cur & !0xf0) | (mode << 4))?;
                selector_changed = true;
                for i in 0..tbl.len() {
                    wr(io, tbl[i].0, vals[i])?;
                }
            }
            Ok(())
        })();
        if let Err(e) = bank_res {
            record_first_err(&mut first_err, e);
        }
        if selector_changed {
            if let Err(e) = mask_wr(io, FBIO_SHADOW_SEL, 0xf0, saved.r10f65c & 0xf0) {
                record_first_err(&mut first_err, e);
            }
        }
    }
    if f584 {
        if let Err(e) = wr(io, 0x10_f584, saved.r10f584) {
            record_first_err(&mut first_err, e);
        }
    }
    if ecc0 {
        if let Err(e) = wr(io, 0x10_ecc0, saved.r10ecc0) {
            record_first_err(&mut first_err, e);
        }
    }
    if f160 {
        if let Err(e) = wr(io, 0x10_f160, saved.r10f160) {
            record_first_err(&mut first_err, e);
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[inline(never)]
fn reapply_k2200_p0_fbpa_tables(
    io: &mut impl RegisterIo,
    restore_sel: u32,
) -> Result<(), MclkError> {
    let mut selector_changed = false;
    let res = (|| -> Result<(), MclkError> {
        for &(mode, tbl) in &[(1u32, &MODE1_SHADOW), (2u32, &MODE2_SHADOW)] {
            let cur = rd(io, FBIO_SHADOW_SEL)?;
            wr(io, FBIO_SHADOW_SEL, (cur & !0xf0) | (mode << 4))?;
            selector_changed = true;
            for &(reg, val) in tbl {
                wr(io, reg, val)?;
            }
        }
        mask_wr(io, FBIO_SHADOW_SEL, 0xf0, restore_sel & 0xf0)?;
        selector_changed = false;
        mask_wr(io, 0x10_f584, 0x1100_0000, 0)?;
        wr(io, 0x10_ecc0, 0xffff_ffff)?;
        mask_wr(io, 0x10_f160, 0x10, 0x10)?;
        Ok(())
    })();
    if selector_changed {
        let restore_res = mask_wr(io, FBIO_SHADOW_SEL, 0xf0, restore_sel & 0xf0);
        return match (res, restore_res) {
            (Ok(()), Ok(_)) => Ok(()),
            (Ok(()), Err(rec_err)) => Err(rec_err),
            (Err(cause), Ok(_)) => Err(cause),
            (Err(cause), Err(rec_err)) => Err(MclkError::recovery_failed(cause, rec_err)),
        };
    }
    res
}

#[inline(never)]
fn restore_k2200_fbpa_tables(
    io: &mut impl RegisterIo,
    saved: &SavedK2200Mclk,
) -> Result<(), MclkError> {
    restore_k2200_fbpa_tables_partial(io, saved, true, true, true, true, true)
}

#[inline(never)]
fn init_k2200_fbpa_tables(
    io: &mut impl RegisterIo,
    saved: &SavedK2200Mclk,
) -> Result<(), MclkError> {
    let old_65c = saved.r10f65c & 0xf0;
    let mut selector_changed = false;
    let mut touched_bank1 = false;
    let mut touched_bank2 = false;
    let mut touched_f584 = false;
    let mut touched_ecc0 = false;
    let mut touched_f160 = false;

    let res = (|| -> Result<(), MclkError> {
        for &(mode, tbl) in &[(1u32, &MODE1_SHADOW), (2u32, &MODE2_SHADOW)] {
            let cur = rd(io, FBIO_SHADOW_SEL)?;
            wr(io, FBIO_SHADOW_SEL, (cur & !0xf0) | (mode << 4))?;
            selector_changed = true;
            if mode == 1 {
                touched_bank1 = true;
            } else {
                touched_bank2 = true;
            }
            for &(reg, val) in tbl {
                wr(io, reg, val)?;
            }
        }
        mask_wr(io, FBIO_SHADOW_SEL, 0xf0, old_65c)?;
        selector_changed = false;

        touched_f584 = true;
        mask_wr(io, 0x10_f584, 0x1100_0000, 0)?;
        touched_ecc0 = true;
        wr(io, 0x10_ecc0, 0xffff_ffff)?;
        touched_f160 = true;
        mask_wr(io, 0x10_f160, 0x10, 0x10)?;

        // Pattern SRAM ports (0x10_f900..=0x10_f96c) are write-only training
        // scratch memory unused during normal memory traffic.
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
    })();

    if let Err(cause) = res {
        let mut first_rec_err = None;
        if selector_changed {
            if let Err(e) = mask_wr(io, FBIO_SHADOW_SEL, 0xf0, old_65c) {
                record_first_err(&mut first_rec_err, e);
            }
        }
        if let Err(e) = restore_k2200_fbpa_tables_partial(
            io,
            saved,
            touched_bank1,
            touched_bank2,
            touched_f584,
            touched_ecc0,
            touched_f160,
        ) {
            record_first_err(&mut first_rec_err, e);
        }
        if let Some(rec_err) = first_rec_err {
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }
    Ok(())
}

#[inline(never)]
fn capture_state_into(
    io: &mut impl RegisterIo,
    out: &mut SavedK2200Mclk,
    capture_tables: bool,
) -> Result<(), MclkError> {
    out.captured = false;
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
    out.dram_cfg = rd(io, DRAMPLL_CFG)?;
    out.dram_coeff = rd(io, DRAMPLL_COEFF)?;
    out.ref_cfg = rd(io, REFMPLL_CFG)?;
    out.ref_cfg2 = rd(io, REFMPLL_CFG2)?;
    out.ref_mode = rd(io, REFMPLL_MODE)?;
    out.ref_sync = rd(io, REFMPLL_SYNC)?;
    out.ref_coeff = rd(io, REFMPLL_COEFF)?;
    out.ref_ssd0 = rd(io, REFMPLL_SSD0)?;
    out.ref_ssd1 = rd(io, REFMPLL_SSD1)?;
    out.mclk_ref_src = rd(io, MCLK_REF_SRC)?;
    out.mclk_div = rd(io, MCLK_DIV)?;
    out.mclk_mode_sel = rd(io, MCLK_MODE_SEL)?;
    out.mclk_src_sel = rd(io, MCLK_SRC_SEL)?;
    out.fbpa_cfg0 = rd(io, FBPA_CFG0)?;
    out.fbpa_refctrl = rd(io, FBPA_REFCTRL)?;
    out.r10f250 = rd(io, FBPA_TIMING11)?;
    out.r10f60c = rd(io, FBIO_CFG0)?;
    out.r10f610 = rd(io, FBIO_BYTE_610)?;
    out.r10f614 = rd(io, FBIO_BYTE_614)?;
    out.r10f65c = rd(io, FBIO_SHADOW_SEL)?;
    out.r10f698 = rd(io, FBIO_DELAY_698)?;
    out.r10f69c = rd(io, FBIO_DELAY_69C)?;
    out.r10f6b8 = rd(io, FBIO_DELAY_6B8)?;
    out.r10f6bc = rd(io, FBIO_DELAY_6BC)?;
    out.r10f800 = rd(io, FBIO_SPARE_800)?;
    out.r10f808 = rd(io, FBIO_CFG1)?;
    out.r10f824 = rd(io, FBIO_CFG2)?;
    out.r10f82c = rd(io, FBIO_CFG3)?;
    out.r10f830 = rd(io, FBIO_CFG4)?;
    out.r10f870 = rd(io, FBIO_CFG_870)?;
    out.r100778 = rd(io, LTC_CFG_778)?;
    out.r10f910 = rd(io, FBIO_TRAIN_910)?;
    out.r10f914 = rd(io, FBIO_TRAIN_914)?;
    out.r10f978 = rd(io, FBIO_TRAIN_978)?;
    out.mr0 = rd(io, FBPA_MR0)?;
    out.mr1 = rd(io, FBPA_MR1)?;
    out.mr3 = rd(io, FBPA_MR3)?;
    out.mr5 = rd(io, FBPA_MR5)?;
    out.mr6 = rd(io, FBPA_MR6)?;
    out.mr7 = rd(io, FBPA_MR7)?;
    out.mr8 = rd(io, FBPA_MR8)?;
    if capture_tables {
        out.r10f584 = rd(io, 0x10_f584)?;
        // `0x10_ecc0` legitimately holds `0xffff_ffff` after `init_k2200_fbpa_tables`,
        // so allow `u32::MAX` while still rejecting other PRI fault words.
        let r10ecc0 = io.read32(0x10_ecc0).map_err(|status| MclkError::Register {
            offset: 0x10_ecc0,
            status,
        })?;
        if r10ecc0 != u32::MAX && is_bus_error(r10ecc0) {
            return Err(MclkError::Readback {
                offset: 0x10_ecc0,
                value: r10ecc0,
            });
        }
        out.r10ecc0 = r10ecc0;
        out.r10f160 = rd(io, 0x10_f160)?;
        let old_65c = out.r10f65c & 0xf0;
        let mut selector_changed = false;
        let shadow_res = (|| -> Result<(), MclkError> {
            let cur = out.r10f65c;
            wr(io, FBIO_SHADOW_SEL, (cur & !0xf0) | (1 << 4))?;
            selector_changed = true;
            for i in 0..MODE1_SHADOW.len() {
                out.mode1_shadow[i] = rd(io, MODE1_SHADOW[i].0)?;
            }
            let cur = rd(io, FBIO_SHADOW_SEL)?;
            wr(io, FBIO_SHADOW_SEL, (cur & !0xf0) | (2 << 4))?;
            for i in 0..MODE2_SHADOW.len() {
                out.mode2_shadow[i] = rd(io, MODE2_SHADOW[i].0)?;
            }
            Ok(())
        })();
        if selector_changed {
            let restore_res = mask_wr(io, FBIO_SHADOW_SEL, 0xf0, old_65c);
            match (shadow_res, restore_res) {
                (Ok(()), Ok(_)) => {}
                (Ok(()), Err(rec_err)) => return Err(MclkError::recovery_failed(rec_err, rec_err)),
                (Err(cause), Ok(_)) => return Err(cause),
                (Err(cause), Err(rec_err)) => {
                    return Err(MclkError::recovery_failed(cause, rec_err))
                }
            }
        } else {
            shadow_res?;
        }
    }
    out.captured = true;
    Ok(())
}

#[derive(Default)]
struct BoostProgress {
    pre_sr_mr1: bool,
    pre_sr_cfg0: bool,
    pre_sr_train: bool,
    in_self_refresh: bool,
    exit_sr_partial: bool,
    in_sr_pre_pll: bool,
    clock_touched: bool,
    in_sr_post_pll_phy: bool,
    timings_written: usize,
    post_sr_active: bool,
}

#[derive(Default)]
struct RestoreProgress {
    arbiter_written: usize,
    pre_sr_cfg0: bool,
    pre_sr_train: bool,
    in_self_refresh: bool,
    exit_sr_partial: bool,
    in_sr_pre_pll: bool,
    clock_touched: bool,
    in_sr_p8_phy: bool,
    timings_written: usize,
    post_sr_active: bool,
}

#[inline(never)]
fn recover_p8_clock_in_sr(
    io: &mut impl RegisterIo,
    saved: &SavedK2200Mclk,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    wr(io, DRAMPLL_CFG, saved.dram_cfg & !1)?;
    wr(io, DRAMPLL_COEFF, saved.dram_coeff)?;
    program_and_lock_refmpll(
        io,
        saved.mclk_ref_src,
        saved.ref_ssd0,
        saved.ref_ssd1,
        saved.ref_coeff,
        saved.ref_mode,
        saved.ref_cfg2,
        None,
        delay_us,
    )?;
    mask_wr(io, MCLK_SRC_SEL, 0, 0x0001_0100)?;
    mask_wr(io, MCLK_SRC_SEL, 0, 0x10)?;
    mask_wr(io, MCLK_MODE_SEL, 0x2, 0x1)?;
    wr(io, MCLK_DIV, saved.mclk_div)?;
    wr(io, MCLK_MODE_SEL, saved.mclk_mode_sel)?;
    wr(io, MCLK_SRC_SEL, saved.mclk_src_sel)?;
    wr(io, FBIO_SPARE_800, saved.r10f800)?;
    Ok(())
}

#[inline(never)]
fn restore_p8_in_sr_regs(
    io: &mut impl RegisterIo,
    saved: &SavedK2200Mclk,
    progress: &BoostProgress,
) -> Result<(), MclkError> {
    if progress.in_sr_post_pll_phy {
        wr(io, FBPA_TIMING11, saved.r10f250)?;
        wr(io, LTC_CFG_778, saved.r100778)?;
        wr(io, FBIO_CFG_870, saved.r10f870)?;
        wr(io, FBIO_CFG1, saved.r10f808 | 0x4000_0000)?;
        wr(io, FBIO_BYTE_610, saved.r10f610)?;
        wr(io, FBIO_BYTE_614, saved.r10f614)?;
        let mut i = 0;
        while i < progress.timings_written {
            wr(io, P0_TIMINGS[i].0, saved.timings[i])?;
            i += 1;
        }
        wr(io, FBIO_CFG4, saved.r10f830)?;
        wr(io, FBIO_CFG3, saved.r10f82c)?;
        wr(io, FBIO_CFG2, saved.r10f824)?;
        wr(io, FBIO_CFG0, saved.r10f60c)?;
        wr(io, FBIO_DELAY_6BC, saved.r10f6bc)?;
        wr(io, FBIO_DELAY_6B8, saved.r10f6b8)?;
        wr(io, FBIO_SHADOW_SEL, saved.r10f65c)?;
        wr(io, FBPA_CFG0, saved.fbpa_cfg0 & !0x800)?;
    }
    if progress.in_sr_pre_pll {
        wr(io, FBIO_CFG4, saved.r10f830)?;
        wr(io, MCLK_MODE_SEL, saved.mclk_mode_sel)?;
        wr(io, FBIO_SPARE_800, saved.r10f800)?;
        wr(io, REFMPLL_SYNC, saved.ref_sync)?;
        wr(io, FBIO_CFG2, saved.r10f824)?;
        wr(io, FBIO_DELAY_69C, saved.r10f69c)?;
        wr(io, FBIO_DELAY_698, saved.r10f698)?;
    }
    Ok(())
}

#[inline(never)]
fn restore_boost_pre_sr_regs(
    io: &mut impl RegisterIo,
    saved: &SavedK2200Mclk,
    mr1: bool,
    cfg0: bool,
    train: bool,
) -> Result<(), MclkError> {
    // a failed write does not skip the later ones: a register left boosted would be
    // captured as the baseline by a fresh snapshot
    let mut first = None;
    if train {
        for (reg, val) in [
            (FBIO_TRAIN_910, saved.r10f910),
            (FBIO_TRAIN_914, saved.r10f914),
        ] {
            if let Err(e) = wr(io, reg, val) {
                record_first_err(&mut first, e);
            }
        }
    }
    if cfg0 {
        if let Err(e) = wr(io, FBPA_CFG0, saved.fbpa_cfg0) {
            record_first_err(&mut first, e);
        }
    }
    if mr1 {
        if let Err(e) = wr(io, FBPA_MR1, saved.mr1) {
            record_first_err(&mut first, e);
        }
    }
    first.map_or(Ok(()), Err)
}

#[inline(never)]
fn recover_p0_clock_in_sr(
    io: &mut impl RegisterIo,
    p0: &SavedK2200Mclk,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    mask_wr(io, DRAMPLL_CFG, 1, 0)?;
    program_and_lock_refmpll(
        io,
        p0.mclk_ref_src,
        p0.ref_ssd0,
        p0.ref_ssd1,
        p0.ref_coeff,
        p0.ref_mode,
        p0.ref_cfg2,
        None,
        delay_us,
    )?;
    if p0.dram_cfg & 1 != 0 {
        wr(io, DRAMPLL_CFG, (p0.dram_cfg & !1) | 0x8000_0000)?;
        wr(io, DRAMPLL_COEFF, p0.dram_coeff)?;
        mask_wr(io, DRAMPLL_CFG, 1, 1)?;
        poll_eq(
            io,
            MCLK_PLL_LOCK,
            PLL_LOCK_DRAM,
            PLL_LOCK_DRAM,
            PLL_LOCK_WAIT_US,
            delay_us,
        )?;
    } else {
        wr(io, DRAMPLL_CFG, p0.dram_cfg & !1)?;
        wr(io, DRAMPLL_COEFF, p0.dram_coeff)?;
    }
    wr(io, MCLK_DIV, p0.mclk_div)?;
    wr(io, MCLK_MODE_SEL, p0.mclk_mode_sel)?;
    wr(io, MCLK_SRC_SEL, p0.mclk_src_sel)?;
    wr(io, FBIO_SPARE_800, p0.r10f800)?;
    Ok(())
}

#[inline(never)]
fn restore_p0_in_sr_regs(
    io: &mut impl RegisterIo,
    p0: &SavedK2200Mclk,
    timings_count: usize,
    pre_pll: bool,
    p8_phy: bool,
) -> Result<(), MclkError> {
    if p8_phy {
        wr(io, FBPA_TIMING11, p0.r10f250)?;
        wr(io, LTC_CFG_778, p0.r100778)?;
        wr(io, FBIO_CFG1, p0.r10f808)?;
        wr(io, FBIO_CFG_870, p0.r10f870)?;
        wr(io, FBIO_BYTE_614, p0.r10f614)?;
        wr(io, FBIO_BYTE_610, p0.r10f610)?;
        let mut i = 0;
        while i < timings_count {
            wr(io, P0_TIMINGS[i].0, p0.timings[i])?;
            i += 1;
        }
        wr(io, FBIO_CFG4, p0.r10f830)?;
        wr(io, FBIO_CFG3, p0.r10f82c)?;
        wr(io, FBIO_CFG2, p0.r10f824)?;
        wr(io, FBIO_CFG0, p0.r10f60c)?;
        wr(io, FBIO_SHADOW_SEL, 0x22)?;
        wr(io, FBIO_DELAY_6B8, p0.r10f6b8)?;
        wr(io, FBIO_DELAY_6BC, p0.r10f6bc)?;
        wr(io, FBIO_SHADOW_SEL, p0.r10f65c)?;
        wr(io, FBIO_DELAY_698, p0.r10f698)?;
        wr(io, FBIO_DELAY_69C, p0.r10f69c)?;
    }
    if pre_pll {
        wr(io, FBIO_CFG4, p0.r10f830)?;
        wr(io, FBIO_SPARE_800, p0.r10f800)?;
        wr(io, FBPA_CFG0, p0.fbpa_cfg0 & !0x800)?;
        wr(io, FBIO_CFG1, p0.r10f808)?;
        wr(io, REFMPLL_SYNC, p0.ref_sync)?;
        wr(io, FBIO_CFG2, p0.r10f824)?;
        wr(io, FBIO_DELAY_69C, p0.r10f69c)?;
        wr(io, FBIO_DELAY_698, p0.r10f698)?;
    }
    Ok(())
}

#[inline(never)]
fn restore_arb_regs(
    io: &mut impl RegisterIo,
    state: &SavedK2200Mclk,
    count: usize,
) -> Result<(), MclkError> {
    let vals = arb_entries(state);
    let mut i = 0;
    while i < count {
        wr(io, vals[i].0, vals[i].1)?;
        i += 1;
    }
    Ok(())
}

#[inline(never)]
fn restore_p0_to_p8_while_fb_blocked(
    io: &mut impl RegisterIo,
    saved: &SavedK2200Mclk,
    progress: &mut RestoreProgress,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    progress.pre_sr_cfg0 = true;
    mask_wr(io, FBPA_CFG0, 0x800, 0)?;
    progress.pre_sr_train = true;
    ram_train(io, 0x0102_0000, 0x000c_0000, delay_us)?;
    enter_self_refresh(io, delay_us)?;
    progress.in_self_refresh = true;

    // Temporary in-SR pre-PLL clears; captured `saved.r10f698`/`r10f69c` are restored
    // immediately after the ReferencePll switch completes below.
    progress.in_sr_pre_pll = true;
    wr(io, FBIO_DELAY_698, 0)?;
    wr(io, FBIO_DELAY_69C, 0)?;
    mask_wr(io, FBIO_CFG2, 0xb70f_07e0, 0x0003_07e0)?;
    wr(io, REFMPLL_SYNC, saved.ref_sync)?;

    // Pre-PLL transition 2 -> 1.
    mask_wr(io, FBIO_CFG1, 0x0008_0000, 0)?;
    mask_wr(io, FBPA_CFG0, 0x1800_8000, 0x0000_8000)?;
    mask_wr(io, FBIO_SPARE_800, 0, 0x4)?;
    mask_wr(io, FBIO_CFG4, 0x8000, 0x0104_0010)?;
    mask_wr(io, FBIO_CFG4, 0x0100_0000, 0)?;

    // Prepare MCLK source-select mux (0x1373f4) for transition from DRAMPLL back to ReferencePll.
    progress.clock_touched = true;
    mask_wr(io, MCLK_SRC_SEL, 0, 0x1100)?;
    mask_wr(io, MCLK_SRC_SEL, 0, 0x10)?;
    mask_wr(io, MCLK_SRC_SEL, 0x3, 0)?;
    mask_wr(io, MCLK_SRC_SEL, 0x10, 0)?;

    wr(io, DRAMPLL_CFG, saved.dram_cfg & !1)?;
    program_and_lock_refmpll(
        io,
        saved.mclk_ref_src,
        saved.ref_ssd0,
        saved.ref_ssd1,
        saved.ref_coeff,
        saved.ref_mode,
        saved.ref_cfg2,
        Some(saved.dram_coeff),
        delay_us,
    )?;

    mask_wr(io, MCLK_SRC_SEL, 0, 0x0001_0100)?;
    mask_wr(io, MCLK_SRC_SEL, 0, 0x10)?;

    mask_wr(io, MCLK_MODE_SEL, 0x2, 0x1)?;

    // Latch captured ReferencePll MCLK source-select mux state (0x1373f4).
    wr(io, MCLK_DIV, saved.mclk_div)?;
    wr(io, MCLK_MODE_SEL, saved.mclk_mode_sel)?;
    wr(io, MCLK_SRC_SEL, saved.mclk_src_sel)?;
    wr(io, FBIO_SPARE_800, saved.r10f800)?;

    mask_wr(io, FBIO_CFG4, 0x00c0_0000, 0x0024_0001)?;

    // Restore P8 PHY & FBPA timings from the captured baseline snapshot.
    progress.in_sr_p8_phy = true;
    wr(io, FBIO_SHADOW_SEL, 0x22)?;
    wr(io, FBIO_DELAY_6B8, saved.r10f6b8)?;
    wr(io, FBIO_DELAY_6BC, saved.r10f6bc)?;
    wr(io, FBIO_SHADOW_SEL, saved.r10f65c)?;
    wr(io, FBIO_DELAY_698, saved.r10f698)?;
    wr(io, FBIO_DELAY_69C, saved.r10f69c)?;
    wr(io, FBIO_CFG0, saved.r10f60c)?;
    wr(io, FBIO_CFG2, saved.r10f824)?;
    wr(io, FBIO_CFG3, saved.r10f82c)?;
    wr(io, FBIO_CFG4, saved.r10f830)?;

    let mut i = 0;
    while i < P0_TIMINGS.len() {
        wr(io, P0_TIMINGS[i].0, saved.timings[i])?;
        i += 1;
        progress.timings_written = i;
    }
    wr(io, FBIO_BYTE_610, saved.r10f610)?;
    wr(io, FBIO_BYTE_614, saved.r10f614)?;
    wr(io, FBIO_CFG1, saved.r10f808)?;
    wr(io, FBIO_CFG_870, saved.r10f870)?;
    wr(io, LTC_CFG_778, saved.r100778)?;
    wr(io, FBPA_TIMING11, saved.r10f250)?;

    if let Err((e, still_in_sr)) = exit_self_refresh_tracked(io, saved.fbpa_refctrl, delay_us) {
        if !still_in_sr {
            progress.in_self_refresh = false;
            progress.exit_sr_partial = true;
        }
        return Err(e);
    }
    progress.in_self_refresh = false;
    progress.post_sr_active = true;

    mask_wr(io, FBPA_MR3, 0xfff, saved.mr3 & 0xfff)?;
    wr(io, FBPA_MR0, saved.mr0)?;
    mask_wr(io, FBPA_MR8, 0xfff, saved.mr8 & 0xfff)?;
    delay_us(2);
    mask_wr(io, FBPA_MR1, 0xfff, saved.mr1 & 0xfff)?;
    mask_wr(io, FBPA_MR5, 0xfff, saved.mr5 & 0xfff)?;
    mask_wr(io, FBPA_MR6, 0xfff, saved.mr6 & 0xfff)?;
    mask_wr(io, FBPA_MR7, 0xfff, saved.mr7 & 0xfff)?;

    issue_nop(io, delay_us)?;

    wr(io, FBIO_TRAIN_978, saved.r10f978)?;
    mask_wr(io, FBIO_CFG4, 0, 1)?;
    ram_train(io, 0xbc0f_0000, 0x880a_0000, delay_us)?;
    delay_us(2);
    wr(io, FBIO_TRAIN_910, saved.r10f910)?;
    wr(io, FBIO_TRAIN_914, saved.r10f914)?;
    mask_wr(io, FBIO_CFG4, 0x0100_0000, 0x0100_0000)?;
    wr(io, FBIO_CFG4, saved.r10f830)?;
    Ok(())
}

#[inline(never)]
fn finish_restore_post_sr_recovery(
    io: &mut impl RegisterIo,
    p0: &SavedK2200Mclk,
    arbiter_written: usize,
    block: FbBlockGuard,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), (MclkError, bool)> {
    recover_restore_post_sr_to_p0(io, p0, delay_us).map_err(|e| (e, false))?;
    wr(io, FBPA_CFG0, p0.fbpa_cfg0).map_err(|e| (e, false))?;
    restore_arb_regs(io, p0, arbiter_written).map_err(|e| (e, false))?;
    fb_unblock(io, block, delay_us).map_err(|e| (e, true))
}

#[inline(never)]
fn recover_restore_post_sr_to_p0(
    io: &mut impl RegisterIo,
    p0: &SavedK2200Mclk,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), MclkError> {
    enter_self_refresh(io, delay_us)?;
    recover_p0_clock_in_sr(io, p0, delay_us)?;
    restore_p0_in_sr_regs(io, p0, P0_TIMINGS.len(), true, true)?;
    exit_self_refresh(io, p0.fbpa_refctrl, delay_us)?;
    wr(io, FBPA_MR3, p0.mr3)?;
    wr(io, FBPA_MR0, p0.mr0)?;
    wr(io, FBPA_MR8, p0.mr8)?;
    delay_us(2);
    wr(io, FBPA_MR1, p0.mr1)?;
    wr(io, FBPA_MR5, p0.mr5)?;
    wr(io, FBPA_MR6, p0.mr6)?;
    wr(io, FBPA_MR7, p0.mr7)?;
    issue_nop(io, delay_us)?;
    wr(io, FBIO_TRAIN_978, p0.r10f978)?;
    ram_train(io, 0xbc0f_0000, 0xa40e_0000, delay_us)?;
    delay_us(2);
    wr(io, FBIO_SPARE_800, p0.r10f800)?;
    wr(io, FBIO_TRAIN_910, p0.r10f910)?;
    wr(io, FBIO_TRAIN_914, p0.r10f914)?;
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

    let mut diag_saved = SavedK2200Mclk::EMPTY;
    capture_state_into(io, &mut diag_saved, true)?;
    init_k2200_fbpa_tables(io, &diag_saved)?;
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

    let block = fb_block(io, 0, &mut delay_us)?;
    let mut diag = MclkStageDiag {
        fb_pause_acked: block.fb_pause_acked,
        pmu_out_during: 0,
        r1620: block.r1620,
        r26f0: block.r26f0,
        r10f200_during: 0,
        r1373f4,
    };

    let mut in_self_refresh = false;
    let mut exit_sr_partial = false;
    let mut orig_refctrl = 0x8000_0000;
    let body = (|| -> Result<(), MclkError> {
        diag.pmu_out_during = rd(io, PMU_OUTPUT)?;
        diag.r10f200_during = rd(io, FBPA_CFG0)?;
        if stage == 3 {
            orig_refctrl = rd(io, FBPA_REFCTRL)?;
            enter_self_refresh(io, &mut delay_us)?;
            in_self_refresh = true;
            delay_us(2);
            if let Err((e, still_in_sr)) =
                exit_self_refresh_tracked(io, orig_refctrl, &mut delay_us)
            {
                if !still_in_sr {
                    in_self_refresh = false;
                    exit_sr_partial = true;
                }
                return Err(e);
            }
            in_self_refresh = false;
        }
        Ok(())
    })();

    if let Err(cause) = body {
        if cause.is_recovery_failed() {
            // `enter_self_refresh` failed to restore self-refresh/REFCTRL; keep
            // framebuffer exclusion held.
            return Err(cause);
        }
        if exit_sr_partial {
            if let Err(rec_err) = enter_self_refresh(io, &mut delay_us) {
                return Err(MclkError::recovery_failed(cause, rec_err));
            }
            in_self_refresh = true;
        }
        if in_self_refresh {
            if let Err(rec_err) = exit_self_refresh(io, orig_refctrl, &mut delay_us) {
                return Err(MclkError::recovery_failed(cause, rec_err));
            }
        }
        if let Err(rec_err) = fb_unblock(io, block, &mut delay_us) {
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }
    fb_unblock(io, block, &mut delay_us)?;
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
    let disp_lock = rd(io, DISP_FB_LOCK)?;
    if saved.recovery_pending
        || (disp_lock == HELD_LOCK && (!saved.unlock_retry_only || saved.disp_fb_lock == 0))
    {
        return Err(MclkError::UnexpectedState {
            offset: DISP_FB_LOCK,
            value: disp_lock,
        });
    }

    if rd(io, REFMPLL_COEFF)? == 0 {
        return Err(MclkError::InvalidTarget);
    }

    let prior_lock = saved.disp_fb_lock;
    if let Err(err) = capture_state_into(io, saved, true) {
        saved.disp_fb_lock = prior_lock;
        if err.is_recovery_failed() {
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
        }
        return Err(err);
    }
    saved.disp_fb_lock = prior_lock;
    if saved.ref_coeff == 0 {
        saved.captured = false;
        return Err(MclkError::InvalidTarget);
    }
    if let Err(err) = init_k2200_fbpa_tables(io, saved) {
        if err.is_recovery_failed() {
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
        }
        return Err(err);
    }
    if let Err(cause) = mask_wr(io, FBIO_CFG1, 0x4000_0000, 0x4000_0000) {
        if let Err(rec_err) = restore_k2200_fbpa_tables(io, saved) {
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }

    let block = match fb_block(io, prior_lock, &mut delay_us) {
        Ok(b) => b,
        Err(cause) => {
            let mut first_rec_err = None;
            if let Err(e) = wr(io, FBIO_CFG1, saved.r10f808) {
                record_first_err(&mut first_rec_err, e);
            }
            if let Err(e) = restore_k2200_fbpa_tables(io, saved) {
                record_first_err(&mut first_rec_err, e);
            }
            if let Some(rec_err) = first_rec_err {
                saved.recovery_pending = true;
                saved.unlock_retry_only = false;
                return Err(MclkError::recovery_failed(cause, rec_err));
            }
            return Err(cause);
        }
    };
    saved.disp_fb_lock = block.r62c000;
    saved.fb_pause_acked = block.fb_pause_acked;
    saved.unlock_retry_only = false;

    let mut progress = BoostProgress::default();
    let body = (|| -> Result<(), MclkError> {
        progress.pre_sr_mr1 = true;
        mask_wr(io, FBPA_MR1, 0x03c, 0x024)?;
        progress.pre_sr_cfg0 = true;
        mask_wr(io, FBPA_CFG0, 0x0000_0800, 0)?;
        progress.pre_sr_train = true;
        ram_train(io, 0x0102_0000, 0x000c_0000, &mut delay_us)?;
        enter_self_refresh(io, &mut delay_us)?;
        progress.in_self_refresh = true;

        progress.in_sr_pre_pll = true;
        wr(io, FBIO_DELAY_698, 0)?;
        wr(io, FBIO_DELAY_69C, 0)?;
        mask_wr(io, FBIO_CFG2, 0x800f_07e3, 0x800b_0780)?;
        mask_wr(io, REFMPLL_SYNC, 0x0001_0000, 0)?;

        // Pre-PLL transition 1 -> 2.
        mask_wr(io, FBIO_SPARE_800, 0x4, 0)?;
        mask_wr(io, MCLK_MODE_SEL, 0, 0x2)?;
        mask_wr(io, FBIO_CFG4, 0x0080_0001, 0x0040_8010)?;

        // Prepare MCLK source-select mux (0x1373f4) for transition from ReferencePll to DRAMPLL.
        progress.clock_touched = true;
        wr(io, MCLK_SRC_SEL, 0x0001_0011)?;
        wr(io, MCLK_SRC_SEL, 0x0001_0010)?;
        wr(io, MCLK_SRC_SEL, 0x0001_0000)?;

        mask_wr(io, DRAMPLL_CFG, 1, 0)?;
        program_and_lock_refmpll(
            io,
            0,
            (saved.ref_ssd0 & !0xffff_0000) | K2200_P0_REF_SSD0_HI,
            K2200_P0_REF_SSD1,
            0x000f_0001 | (u32::from(target.ref_n1) << 8),
            0x0000_0300,
            saved.ref_cfg2 & !0x0008_0000,
            None,
            &mut delay_us,
        )?;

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
        progress.in_sr_post_pll_phy = true;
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

        let mut i = 0;
        while i < P0_TIMINGS.len() {
            wr(io, P0_TIMINGS[i].0, P0_TIMINGS[i].1)?;
            i += 1;
            progress.timings_written = i;
        }
        mask_wr(io, FBIO_BYTE_614, 0x7000_0000, 0x6000_0000)?;
        mask_wr(io, FBIO_BYTE_610, 0x7000_0000, 0x6000_0000)?;
        mask_wr(io, FBIO_CFG1, 0x33f0_0000, 0x32a0_0000)?;
        wr(io, FBIO_CFG_870, 0)?;
        mask_wr(io, LTC_CFG_778, 0x700, 0x600)?;
        mask_wr(io, FBPA_TIMING11, 0x3f0, 0x0c0)?;

        if let Err((e, still_in_sr)) = exit_self_refresh_tracked(io, 0x8000_0000, &mut delay_us) {
            if !still_in_sr {
                progress.in_self_refresh = false;
                progress.exit_sr_partial = true;
            }
            return Err(e);
        }
        progress.in_self_refresh = false;
        progress.post_sr_active = true;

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

    if let Err(cause) = body {
        if cause.is_recovery_failed() {
            // `enter_self_refresh` or `issue_nop` failed to unwind itself;
            // keep framebuffer exclusion held.
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
            return Err(cause);
        }
        // A failed unblock is kept apart from a failed register restore: the rest of the
        // cleanup still runs, and if it all succeeds only the unlock is left to retry.
        let mut unlock_err = None;
        let rec_res = (|| -> Result<(), MclkError> {
            if progress.post_sr_active {
                let mut rp = RestoreProgress::default();
                restore_p0_to_p8_while_fb_blocked(io, saved, &mut rp, &mut delay_us)?;
                wr(io, FBPA_CFG0, saved.fbpa_cfg0)?;
                restore_k2200_fbpa_tables(io, saved)?;
                unlock_err = fb_unblock(io, block, &mut delay_us).err();
                return Ok(());
            }
            if progress.in_self_refresh || progress.exit_sr_partial {
                if progress.exit_sr_partial {
                    enter_self_refresh(io, &mut delay_us)?;
                }
                if progress.clock_touched {
                    recover_p8_clock_in_sr(io, saved, &mut delay_us)?;
                }
                restore_p8_in_sr_regs(io, saved, &progress)?;
                exit_self_refresh(io, saved.fbpa_refctrl, &mut delay_us)?;
                restore_boost_pre_sr_regs(
                    io,
                    saved,
                    progress.pre_sr_mr1,
                    progress.pre_sr_cfg0,
                    progress.pre_sr_train,
                )?;
                wr(io, FBIO_CFG1, saved.r10f808)?;
                restore_k2200_fbpa_tables(io, saved)?;
                unlock_err = fb_unblock(io, block, &mut delay_us).err();
                return Ok(());
            }
            restore_boost_pre_sr_regs(
                io,
                saved,
                progress.pre_sr_mr1,
                progress.pre_sr_cfg0,
                progress.pre_sr_train,
            )?;
            wr(io, FBIO_CFG1, saved.r10f808)?;
            restore_k2200_fbpa_tables(io, saved)?;
            unlock_err = fb_unblock(io, block, &mut delay_us).err();
            Ok(())
        })();
        if let Err(rec_err) = rec_res {
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        if let Some(unlock_err) = unlock_err {
            saved.unlock_retry_only = true;
            saved.recovery_pending = false;
            return Err(MclkError::recovery_failed(cause, unlock_err));
        }
        return Err(cause);
    }

    if let Err(unblock_err) = fb_unblock(io, block, &mut delay_us) {
        let mut rp = RestoreProgress::default();
        if let Err(rec_err) = restore_p0_to_p8_while_fb_blocked(io, saved, &mut rp, &mut delay_us) {
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
            return Err(MclkError::recovery_failed(unblock_err, rec_err));
        }
        if let Err(rec_err) = wr(io, FBPA_CFG0, saved.fbpa_cfg0) {
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
            return Err(MclkError::recovery_failed(unblock_err, rec_err));
        }
        if let Err(rec_err) = restore_k2200_fbpa_tables(io, saved) {
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
            return Err(MclkError::recovery_failed(unblock_err, rec_err));
        }
        if let Err(retry_err) = fb_unblock(io, block, &mut delay_us) {
            // P8 state, CFG0, and shadow tables are fully restored; only unlocking
            // DISP_FB_LOCK failed, so allow retrying boost with the same `saved`.
            saved.unlock_retry_only = true;
            saved.recovery_pending = false;
            return Err(MclkError::recovery_failed(unblock_err, retry_err));
        }
        saved.unlock_retry_only = false;
        saved.recovery_pending = false;
        return Err(unblock_err);
    }

    let post_res = (|| -> Result<(), MclkError> {
        mask_wr(io, FBPA_CFG0, 0x800, 0x800)?;
        for &(reg, val) in &P0_ARBITER {
            wr(io, reg, val)?;
        }
        Ok(())
    })();
    if let Err(cause) = post_res {
        if let Err(rec_err) = restore_gm107_k2200_mclk(io, saved, &mut delay_us) {
            // Preserve the recovery flags set by `restore_gm107_k2200_mclk`.
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }
    saved.recovery_pending = false;
    saved.unlock_retry_only = false;
    Ok(())
}

/// Restores a Quadro K2200 from cascaded P0 GDDR5 MCLK back to its captured P8 state.
#[inline(never)]
pub fn restore_gm107_k2200_mclk(
    io: &mut impl RegisterIo,
    saved: &mut SavedK2200Mclk,
    mut delay_us: impl FnMut(u32),
) -> Result<(), MclkError> {
    if !saved.captured || (saved.mclk_src_sel & 0xf) != 1 || saved.ref_coeff == 0 {
        return Err(MclkError::InvalidTarget);
    }
    if saved.recovery_pending {
        let disp_lock = rd(io, DISP_FB_LOCK)?;
        return Err(MclkError::UnexpectedState {
            offset: DISP_FB_LOCK,
            value: disp_lock,
        });
    }
    let cur_src = rd(io, MCLK_SRC_SEL)?;
    if (cur_src & 0xf) != 2 {
        return Err(MclkError::UnexpectedState {
            offset: MCLK_SRC_SEL,
            value: cur_src,
        });
    }
    let mut p0 = SavedK2200Mclk::empty_on_stack();
    capture_state_into(io, &mut p0, false)?;
    p0.disp_fb_lock = saved.disp_fb_lock;

    let mut progress = RestoreProgress::default();
    let arb_res = (|| -> Result<(), MclkError> {
        let saved_arbs = arb_entries(saved);
        let mut i = 0;
        while i < saved_arbs.len() {
            wr(io, saved_arbs[i].0, saved_arbs[i].1)?;
            i += 1;
            progress.arbiter_written = i;
        }
        Ok(())
    })();
    if let Err(cause) = arb_res {
        if let Err(rec_err) = restore_arb_regs(io, &p0, progress.arbiter_written) {
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }

    let block = match fb_block(io, saved.disp_fb_lock, &mut delay_us) {
        Ok(b) => b,
        Err(cause) => {
            if let Err(rec_err) = restore_arb_regs(io, &p0, progress.arbiter_written) {
                saved.recovery_pending = true;
                saved.unlock_retry_only = false;
                return Err(MclkError::recovery_failed(cause, rec_err));
            }
            return Err(cause);
        }
    };

    let body = restore_p0_to_p8_while_fb_blocked(io, saved, &mut progress, &mut delay_us);
    if let Err(cause) = body {
        if cause.is_recovery_failed() {
            // `enter_self_refresh` or `issue_nop` failed to unwind itself;
            // keep framebuffer exclusion held.
            saved.recovery_pending = true;
            saved.unlock_retry_only = false;
            return Err(cause);
        }
        let mut unlock_only = false;
        let rec_res = (|| -> Result<(), MclkError> {
            if progress.post_sr_active {
                return finish_restore_post_sr_recovery(
                    io,
                    &p0,
                    progress.arbiter_written,
                    block,
                    &mut delay_us,
                )
                .map_err(|(e, only_unlock)| {
                    unlock_only = only_unlock;
                    e
                });
            }
            if progress.in_self_refresh || progress.exit_sr_partial {
                if progress.exit_sr_partial {
                    enter_self_refresh(io, &mut delay_us)?;
                }
                if progress.clock_touched {
                    recover_p0_clock_in_sr(io, &p0, &mut delay_us)?;
                }
                restore_p0_in_sr_regs(
                    io,
                    &p0,
                    progress.timings_written,
                    progress.in_sr_pre_pll,
                    progress.in_sr_p8_phy,
                )?;
                exit_self_refresh(io, p0.fbpa_refctrl, &mut delay_us)?;
                if progress.pre_sr_train {
                    wr(io, FBIO_TRAIN_910, p0.r10f910)?;
                    wr(io, FBIO_TRAIN_914, p0.r10f914)?;
                }
                if progress.pre_sr_cfg0 {
                    wr(io, FBPA_CFG0, p0.fbpa_cfg0)?;
                }
                restore_arb_regs(io, &p0, progress.arbiter_written)?;
                fb_unblock(io, block, &mut delay_us).inspect_err(|_| {
                    unlock_only = true;
                })?;
                return Ok(());
            }
            if progress.pre_sr_train {
                wr(io, FBIO_TRAIN_910, p0.r10f910)?;
                wr(io, FBIO_TRAIN_914, p0.r10f914)?;
            }
            if progress.pre_sr_cfg0 {
                wr(io, FBPA_CFG0, p0.fbpa_cfg0)?;
            }
            restore_arb_regs(io, &p0, progress.arbiter_written)?;
            fb_unblock(io, block, &mut delay_us).inspect_err(|_| {
                unlock_only = true;
            })?;
            Ok(())
        })();
        if let Err(rec_err) = rec_res {
            saved.recovery_pending = !unlock_only;
            saved.unlock_retry_only = unlock_only;
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }

    if let Err(unblock_err) = fb_unblock(io, block, &mut delay_us) {
        if let Err((rec_err, unlock_only)) =
            finish_restore_post_sr_recovery(io, &p0, progress.arbiter_written, block, &mut delay_us)
        {
            saved.recovery_pending = !unlock_only;
            saved.unlock_retry_only = unlock_only;
            return Err(MclkError::recovery_failed(unblock_err, rec_err));
        }
        return Err(unblock_err);
    }

    let mut tables_touched = false;
    let finalize = (|| -> Result<(), MclkError> {
        wr(io, FBPA_CFG0, saved.fbpa_cfg0)?;
        tables_touched = true;
        restore_k2200_fbpa_tables(io, saved)?;
        Ok(())
    })();
    if let Err(cause) = finalize {
        let mut unlock_only = false;
        let rec_res = (|| -> Result<(), MclkError> {
            let blk = fb_block(io, saved.disp_fb_lock, &mut delay_us)?;
            if tables_touched {
                reapply_k2200_p0_fbpa_tables(io, p0.r10f65c & 0xf0)?;
            }
            finish_restore_post_sr_recovery(io, &p0, progress.arbiter_written, blk, &mut delay_us)
                .map_err(|(e, only_unlock)| {
                    unlock_only = only_unlock;
                    e
                })?;
            Ok(())
        })();
        if let Err(rec_err) = rec_res {
            saved.recovery_pending = !unlock_only;
            saved.unlock_retry_only = unlock_only;
            return Err(MclkError::recovery_failed(cause, rec_err));
        }
        return Err(cause);
    }
    saved.recovery_pending = false;
    saved.unlock_retry_only = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use crate::rmapi::status;
    use std::collections::BTreeMap;

    struct MockK2200 {
        regs: BTreeMap<u32, u32>,
        shadow1: BTreeMap<u32, u32>,
        shadow2: BTreeMap<u32, u32>,
        writes: usize,
        disp_lock_writes: usize,
        fail_write: Option<(u32, usize, NvStatus)>,
        fail_write_matches: BTreeMap<u32, usize>,
        fail_read: Option<(u32, usize, NvStatus)>,
        fail_read_matches: BTreeMap<u32, usize>,
        fail_ref_lock: bool,
        fail_dram_lock: bool,
        fail_train_once: Option<u32>,
        train_busy_polls: u32,
        train_polls_seen: u32,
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
                (REFMPLL_SSD0, 0x1000_1009),
                (REFMPLL_SSD1, 0x08cd_1000),
                (REFMPLL_SYNC, 0x0001_0000),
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
                (0x10_f584, 0x1500_4000),
                (0x10_ecc0, 0x1234_5678),
                (0x10_f160, 0x0000_0003),
            ];
            let mut regs = BTreeMap::new();
            for &(k, v) in init {
                regs.insert(k, v);
            }
            let mut shadow1 = BTreeMap::new();
            let mut shadow2 = BTreeMap::new();
            for (idx, &(k, _)) in MODE1_SHADOW.iter().enumerate() {
                shadow1.insert(k, 0x1111_0000 | (idx as u32));
            }
            for (idx, &(k, _)) in MODE2_SHADOW.iter().enumerate() {
                shadow2.insert(k, 0x2222_0000 | (idx as u32));
            }
            Self {
                regs,
                shadow1,
                shadow2,
                writes: 0,
                disp_lock_writes: 0,
                fail_write: None,
                fail_write_matches: BTreeMap::new(),
                fail_read: None,
                fail_read_matches: BTreeMap::new(),
                fail_ref_lock: false,
                fail_dram_lock: false,
                fail_train_once: None,
                train_busy_polls: 0,
                train_polls_seen: 0,
            }
        }

        fn is_shadow_reg(offset: u32) -> bool {
            MODE1_SHADOW.iter().any(|&(r, _)| r == offset)
        }

        fn shadow_bank(&self) -> u32 {
            (self.regs.get(&FBIO_SHADOW_SEL).copied().unwrap_or(0) >> 4) & 0xf
        }
    }

    impl RegisterIo for MockK2200 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some((target, nth, status)) = self.fail_read {
                if offset == target {
                    let count = self.fail_read_matches.entry(offset).or_insert(0);
                    *count += 1;
                    if *count == nth {
                        return Err(status);
                    }
                }
            }
            if matches!(offset, FBIO_TRAIN_STATUS0 | FBIO_TRAIN_STATUS1) {
                if self.train_busy_polls > 0 {
                    self.train_polls_seen += 1;
                    self.train_busy_polls -= 1;
                    return Ok(0x1);
                }
            }
            if offset == FBIO_TRAIN_STATUS0 && self.fail_train_once == Some(offset) {
                if self.regs.get(&FBIO_TRAIN_910).copied().unwrap_or(0) & 0x8000_0000 != 0 {
                    // Trigger timeout only during the pre-MR training write.
                    if self.regs.get(&FBIO_TRAIN_910).copied().unwrap_or(0) == 0xa401_0000 {
                        return Ok(0x1);
                    }
                }
            }
            if Self::is_shadow_reg(offset) {
                match self.shadow_bank() {
                    1 => return Ok(*self.shadow1.get(&offset).unwrap_or(&0)),
                    2 => return Ok(*self.shadow2.get(&offset).unwrap_or(&0)),
                    _ => {}
                }
            }
            Ok(*self.regs.get(&offset).unwrap_or(&0))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if let Some((target, nth, status)) = self.fail_write {
                if offset == target {
                    let count = self.fail_write_matches.entry(offset).or_insert(0);
                    *count += 1;
                    if *count == nth {
                        return Err(status);
                    }
                }
            }
            self.writes += 1;
            if offset == DISP_FB_LOCK {
                self.disp_lock_writes += 1;
            }
            if Self::is_shadow_reg(offset) {
                match self.shadow_bank() {
                    1 => {
                        self.shadow1.insert(offset, value);
                        return Ok(());
                    }
                    2 => {
                        self.shadow2.insert(offset, value);
                        return Ok(());
                    }
                    _ => {}
                }
            }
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
                    let lock = if value & 1 != 0 && !self.fail_ref_lock {
                        lock | PLL_LOCK_REF
                    } else {
                        lock & !PLL_LOCK_REF
                    };
                    self.regs.insert(MCLK_PLL_LOCK, lock);
                }
                DRAMPLL_CFG => {
                    let hw_val = if value & 1 != 0 && !self.fail_dram_lock {
                        value | (1 << 17)
                    } else {
                        value & !(1 << 17)
                    };
                    self.regs.insert(offset, hw_val);
                    let lock = *self.regs.get(&MCLK_PLL_LOCK).unwrap_or(&0);
                    let lock = if value & 1 != 0 && !self.fail_dram_lock {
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
            (FBPA_REFCTRL, 0x8000_0000),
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

        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).expect("restore should succeed");

        let expected_p8: &[(u32, u32)] = &[
            (MCLK_SRC_SEL, 0x0000_1111),
            (MCLK_MODE_SEL, 0x0000_0001),
            (MCLK_DIV, 0x0001_0000),
            (REFMPLL_COEFF, 0x0003_2c01),
            (REFMPLL_SYNC, 0x0001_0000),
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
            (FBPA_REFCTRL, 0x8000_7676),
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
            (0x10_f584, 0x1500_4000),
            (0x10_ecc0, 0x1234_5678),
            (0x10_f160, 0x0000_0003),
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
        for (idx, &(reg, _)) in MODE1_SHADOW.iter().enumerate() {
            assert_eq!(io.shadow1[&reg], 0x1111_0000 | (idx as u32));
        }
        for (idx, &(reg, _)) in MODE2_SHADOW.iter().enumerate() {
            assert_eq!(io.shadow2[&reg], 0x2222_0000 | (idx as u32));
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
        assert!(Gm107MclkTarget::STOCK_P0.is_valid());
        for bad in [
            Gm107MclkTarget {
                ref_n1: 57,
                dram_n2: 25,
            },
            Gm107MclkTarget {
                ref_n1: 57,
                dram_n2: 28,
            },
            Gm107MclkTarget {
                ref_n1: 56,
                dram_n2: 24,
            },
            Gm107MclkTarget {
                ref_n1: 58,
                dram_n2: 24,
            },
        ] {
            assert!(!bad.is_valid(), "target {bad:?} must be rejected");
            assert_eq!(
                boost_gm107_k2200_mclk(
                    &mut io,
                    K2200_PCI_DEVICE,
                    K2200_SUBSYSTEM_ID,
                    bad,
                    &mut saved,
                    |_| {}
                ),
                Err(MclkError::InvalidTarget)
            );
        }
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

            restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {})
                .unwrap_or_else(|e| panic!("cycle {cycle} mclk restore failed: {e:?}"));
            assert_eq!(io.regs[&MCLK_SRC_SEL], 0x0000_1111);
            assert_eq!(io.regs[&REFMPLL_COEFF], 0x0003_2c01);
            assert_eq!(io.regs[&DRAMPLL_CFG] & 1, 0);
            assert_eq!(io.regs[&PMU_OUTPUT] & PMU_FB_PAUSE_BIT, 0);
        }
    }

    #[test]
    fn enter_self_refresh_undoes_partial_entry_on_error() {
        let mut io = MockK2200::new_p8();
        io.fail_write = Some((FBPA_REFRESH, 1, status::GENERIC));
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::Register {
                offset: FBPA_REFRESH,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.regs[&FBPA_REFCTRL], 0x8000_7676);
        assert_eq!(io.regs[&FBPA_CFG0], 0x02cf_9800);
        assert_eq!(io.regs[&FBIO_CFG1], 0x4800_0070);
        assert_eq!(io.regs[&DISP_FB_LOCK], 0x00ff_ffff);

        // Double fault inside enter_self_refresh withholds fb_unblock.
        let mut io2 = MockK2200::new_p8();
        io2.fail_write = Some((FBPA_PRECHARGE, 1, status::GENERIC));
        io2.fail_read = Some((FBPA_CFG0, 4, status::TIMEOUT));
        let mut saved2 = SavedK2200Mclk::EMPTY;
        let err2 = boost_gm107_k2200_mclk(
            &mut io2,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved2,
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            err2,
            MclkError::RecoveryFailed {
                cause: MclkCause::Register {
                    offset: FBPA_PRECHARGE,
                    ..
                },
                ..
            }
        ));
        assert_eq!(io2.regs[&DISP_FB_LOCK], 0x0f0f_0000);
    }

    #[test]
    fn init_fbpa_tables_restores_shadow_selector_on_write_failure() {
        let mut io = MockK2200::new_p8();
        let mut saved = SavedK2200Mclk::EMPTY;
        capture_state_into(&mut io, &mut saved, true).expect("capture");
        io.fail_write = Some((MODE1_SHADOW[0].0, 1, status::GENERIC));
        let err = init_k2200_fbpa_tables(&mut io, &saved).unwrap_err();
        assert_eq!(
            err,
            MclkError::Register {
                offset: MODE1_SHADOW[0].0,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.regs[&FBIO_SHADOW_SEL], 0);
        for (idx, &(reg, _)) in MODE1_SHADOW.iter().enumerate() {
            assert_eq!(io.shadow1[&reg], 0x1111_0000 | (idx as u32));
        }

        // Failure on MODE2_SHADOW[0] restores bank 1 and selector.
        let mut io_m2 = MockK2200::new_p8();
        let mut saved_m2 = SavedK2200Mclk::EMPTY;
        capture_state_into(&mut io_m2, &mut saved_m2, true).expect("capture");
        io_m2.fail_write = Some((MODE2_SHADOW[0].0, 2, status::GENERIC));
        let err_m2 = init_k2200_fbpa_tables(&mut io_m2, &saved_m2).unwrap_err();
        assert_eq!(
            err_m2,
            MclkError::Register {
                offset: MODE2_SHADOW[0].0,
                status: status::GENERIC,
            }
        );
        assert_eq!(io_m2.regs[&FBIO_SHADOW_SEL], 0);
        for (idx, &(reg, _)) in MODE1_SHADOW.iter().enumerate() {
            assert_eq!(io_m2.shadow1[&reg], 0x1111_0000 | (idx as u32));
        }
        for (idx, &(reg, _)) in MODE2_SHADOW.iter().enumerate() {
            assert_eq!(io_m2.shadow2[&reg], 0x2222_0000 | (idx as u32));
        }

        // Failure on 0x10_f160 rolls back 0x10_f584, 0x10_ecc0, 0x10_f160, and both shadow banks.
        let mut io_f160 = MockK2200::new_p8();
        let mut saved_f160 = SavedK2200Mclk::EMPTY;
        capture_state_into(&mut io_f160, &mut saved_f160, true).expect("capture");
        io_f160.fail_write = Some((0x10_f160, 1, status::GENERIC));
        assert!(matches!(
            init_k2200_fbpa_tables(&mut io_f160, &saved_f160),
            Err(MclkError::Register {
                offset: 0x10_f160,
                ..
            })
        ));
        assert_eq!(io_f160.regs[&0x10_f584], 0x1500_4000);
        assert_eq!(io_f160.regs[&0x10_ecc0], 0x1234_5678);
        assert_eq!(io_f160.regs[&0x10_f160], 0x0000_0003);
        for (idx, &(reg, _)) in MODE1_SHADOW.iter().enumerate() {
            assert_eq!(io_f160.shadow1[&reg], 0x1111_0000 | (idx as u32));
            assert_eq!(io_f160.shadow2[&reg], 0x2222_0000 | (idx as u32));
        }

        // Retry succeeds cleanly with original selector preserved.
        io.fail_write = None;
        init_k2200_fbpa_tables(&mut io, &saved).expect("retry should succeed");
        assert_eq!(io.regs[&FBIO_SHADOW_SEL], 0);

        // Double fault surfaces RecoveryFailed.
        let mut io2 = MockK2200::new_p8();
        let mut saved2 = SavedK2200Mclk::EMPTY;
        capture_state_into(&mut io2, &mut saved2, true).expect("capture");
        io2.fail_write = Some((MODE1_SHADOW[0].0, 1, status::GENERIC));
        io2.fail_read = Some((FBIO_SHADOW_SEL, 2, status::TIMEOUT));
        let err2 = init_k2200_fbpa_tables(&mut io2, &saved2).unwrap_err();
        assert!(matches!(
            err2,
            MclkError::RecoveryFailed {
                cause: MclkCause::Register { offset, .. },
                recovery: MclkCause::Register {
                    offset: FBIO_SHADOW_SEL,
                    ..
                },
            } if offset == MODE1_SHADOW[0].0
        ));
    }

    #[test]
    fn fb_block_write_failure_restores_tables_and_cfg1() {
        let mut io = MockK2200::new_p8();
        io.fail_write = Some((DISP_FB_LOCK, 1, status::GENERIC));
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::Register {
                offset: DISP_FB_LOCK,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.regs[&FBIO_CFG1], 0x4800_0070);
        assert_eq!(io.regs[&0x10_f584], 0x1500_4000);
        assert_eq!(io.regs[&0x10_ecc0], 0x1234_5678);
        assert_eq!(io.regs[&0x10_f160], 0x0000_0003);
        assert_eq!(io.regs[&FBIO_SHADOW_SEL], 0);
        for (idx, &(reg, _)) in MODE1_SHADOW.iter().enumerate() {
            assert_eq!(io.shadow1[&reg], 0x1111_0000 | (idx as u32));
            assert_eq!(io.shadow2[&reg], 0x2222_0000 | (idx as u32));
        }
    }

    #[test]
    fn restore_rejects_empty_snapshot_and_non_p0_state_without_writes() {
        let mut io = MockK2200::new_p8();
        let before = io.regs.clone();
        let mut empty = SavedK2200Mclk::EMPTY;
        assert_eq!(
            restore_gm107_k2200_mclk(&mut io, &mut empty, |_| {}),
            Err(MclkError::InvalidTarget)
        );
        assert_eq!(io.writes, 0);
        assert_eq!(io.regs, before);

        let mut saved = SavedK2200Mclk::EMPTY;
        capture_state_into(&mut io, &mut saved, true).expect("capture");
        io.writes = 0;
        assert!(matches!(
            restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}),
            Err(MclkError::UnexpectedState {
                offset: MCLK_SRC_SEL,
                value: 0x0000_1111,
            })
        ));
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn headless_zero_disp_fb_lock_and_busy_training_poll_succeed() {
        let mut io = MockK2200::new_p8();
        io.regs.insert(DISP_FB_LOCK, 0);
        io.train_busy_polls = 2;
        let mut delays = 0u32;
        let mut saved = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |us| delays += us,
        )
        .expect("headless boost");
        assert_eq!(io.disp_lock_writes, 0);
        assert_eq!(io.train_polls_seen, 2);
        assert!(delays >= 2 * POLL_STEP_US);
        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).expect("headless restore");
        assert_eq!(io.disp_lock_writes, 0);
        assert_eq!(io.regs[&DISP_FB_LOCK], 0);
    }

    #[test]
    fn boost_mid_timing_failure_restores_p8_baseline_for_retry() {
        let mut io = MockK2200::new_p8();
        io.fail_write = Some((FBPA_TIMING1, 1, status::GENERIC));
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::Register {
                offset: FBPA_TIMING1,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.regs[&FBPA_TIMING0], 0x040e_1409);
        assert_eq!(io.regs[&MCLK_SRC_SEL], 0x0000_1111);
        assert_eq!(io.regs[&FBPA_SELF_REF], 0x4000_007e);
        assert_eq!(io.regs[&DISP_FB_LOCK], 0x00ff_ffff);

        // Retry captures factory P8 timing and later restore preserves it.
        io.fail_write = None;
        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .expect("retry should succeed");
        assert_eq!(io.regs[&FBPA_TIMING0], 0x144a_7e37);
        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).expect("restore should succeed");
        assert_eq!(io.regs[&FBPA_TIMING0], 0x040e_1409);
    }

    #[test]
    fn boost_post_sr_training_and_arbiter_failures_roll_back_to_p8() {
        // Pre-MR training timeout after exit_self_refresh (`in_self_refresh == false`).
        let mut io = MockK2200::new_p8();
        io.fail_train_once = Some(FBIO_TRAIN_STATUS0);
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::Timeout {
                offset: FBIO_TRAIN_STATUS0,
            }
        );
        assert_eq!(io.regs[&MCLK_SRC_SEL], 0x0000_1111);
        assert_eq!(io.regs[&FBPA_TIMING0], 0x040e_1409);
        assert_eq!(io.regs[&DISP_FB_LOCK], 0x00ff_ffff);
        assert_eq!(io.regs[&FBPA_CFG0], 0x02cf_9800);

        // Post-unblock P0_ARBITER write failure rolls back cleanly to P8.
        let mut io2 = MockK2200::new_p8();
        io2.fail_write = Some((FBPA_ARB_420, 1, status::GENERIC));
        let mut saved2 = SavedK2200Mclk::EMPTY;
        let err2 = boost_gm107_k2200_mclk(
            &mut io2,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved2,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err2,
            MclkError::Register {
                offset: FBPA_ARB_420,
                status: status::GENERIC,
            }
        );
        assert_eq!(io2.regs[&MCLK_SRC_SEL], 0x0000_1111);
        assert_eq!(io2.regs[&FBPA_TIMING0], 0x040e_1409);
        assert_eq!(io2.regs[&FBPA_ARB_468], 0x0000_1005);
        assert_eq!(io2.regs[&DISP_FB_LOCK], 0x00ff_ffff);
    }

    #[test]
    fn boost_rollback_stops_when_refmpll_lock_fails() {
        let mut io = MockK2200::new_p8();
        io.fail_dram_lock = true;
        // First REFMPLL lock succeeds during boost; fail lock once DRAMPLL fails.
        let mut saved = SavedK2200Mclk::EMPTY;
        // Use a custom wrapper so REFMPLL lock fails specifically on the rollback lock.
        struct LockFailOnSecondRef {
            inner: MockK2200,
            ref_enables: usize,
        }
        impl RegisterIo for LockFailOnSecondRef {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == REFMPLL_CFG && value & 1 != 0 {
                    self.ref_enables += 1;
                    if self.ref_enables >= 2 {
                        self.inner.fail_ref_lock = true;
                    }
                }
                self.inner.write32(offset, value)
            }
        }
        let mut wrapped = LockFailOnSecondRef {
            inner: io,
            ref_enables: 0,
        };
        let err = boost_gm107_k2200_mclk(
            &mut wrapped,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::RecoveryFailed {
                cause: MclkCause::Timeout {
                    offset: MCLK_PLL_LOCK,
                },
                recovery: MclkCause::Timeout {
                    offset: MCLK_PLL_LOCK,
                },
            }
        );
        assert_ne!(wrapped.inner.regs[&MCLK_SRC_SEL] & 0xf, 1);
        assert_eq!(wrapped.inner.regs[&FBPA_SELF_REF], 0xc000_007f);
        assert_eq!(wrapped.inner.regs[&DISP_FB_LOCK], 0x0f0f_0000);
    }

    #[test]
    fn restore_failures_recover_p0_or_withhold_fb_unblock() {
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

        // Failure right after enter_self_refresh recovers cleanly back to P0.
        io.fail_write = Some((FBIO_DELAY_698, 1, status::GENERIC));
        let err = restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err,
            MclkError::Register {
                offset: FBIO_DELAY_698,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.regs[&FBPA_SELF_REF], 0x4000_007e);
        assert_eq!(io.regs[&FBPA_REFCTRL], 0x8000_0000);
        assert_eq!(io.regs[&DISP_FB_LOCK], 0x00ff_ffff);
        assert_eq!(io.regs[&MCLK_SRC_SEL] & 0xf, 2);
        assert_eq!(io.regs[&FBPA_ARB_468], 0x0005_0050);

        // Retry restore after REFMPLL lock failure withholds fb_unblock.
        io.fail_write = None;
        io.fail_ref_lock = true;
        let err2 = restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err2,
            MclkError::RecoveryFailed {
                cause: MclkCause::Timeout {
                    offset: MCLK_PLL_LOCK,
                },
                recovery: MclkCause::Timeout {
                    offset: MCLK_PLL_LOCK,
                },
            }
        );
        assert_eq!(io.regs[&FBPA_SELF_REF], 0xc000_007f);
        assert_eq!(io.regs[&DISP_FB_LOCK], 0x0f0f_0000);
    }

    #[test]
    fn pre_sr_restore_continues_past_a_failed_write() {
        struct FailTrain(MockK2200);
        impl RegisterIo for FailTrain {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == FBIO_TRAIN_910 {
                    return Err(status::GENERIC);
                }
                self.0.write32(offset, value)
            }
        }

        let mut io = FailTrain(MockK2200::new_p8());
        let mut saved = SavedK2200Mclk::EMPTY;
        saved.fbpa_cfg0 = 0x1234_0800;
        saved.mr1 = 0x5a;
        assert!(restore_boost_pre_sr_regs(&mut io, &saved, true, true, true).is_err());
        assert_eq!(io.0.regs[&FBPA_CFG0], 0x1234_0800);
        assert_eq!(io.0.regs[&FBPA_MR1], 0x5a);
    }

    #[test]
    fn rollback_unblock_failure_stays_retryable() {
        // boost fails on a timing write, the rollback restores P8 and then fails to
        // release the display lock: the same snapshot can boost again and unlock
        struct FailTimingAndUnblock {
            inner: MockK2200,
            fail_timing: bool,
            fail_unblock: bool,
        }
        impl RegisterIo for FailTimingAndUnblock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == FBPA_TIMING1 && self.fail_timing {
                    self.fail_timing = false;
                    return Err(status::GENERIC);
                }
                if offset == DISP_FB_LOCK && value != 0x0f0f_0000 && self.fail_unblock {
                    self.fail_unblock = false;
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }

        let mut io = FailTimingAndUnblock {
            inner: MockK2200::new_p8(),
            fail_timing: true,
            fail_unblock: true,
        };
        let original_lock = io.inner.regs[&DISP_FB_LOCK];
        let mut saved = SavedK2200Mclk::EMPTY;
        let boost = |io: &mut FailTimingAndUnblock, saved: &mut SavedK2200Mclk| {
            boost_gm107_k2200_mclk(
                io,
                K2200_PCI_DEVICE,
                K2200_SUBSYSTEM_ID,
                Gm107MclkTarget::STOCK_P0,
                saved,
                |_| {},
            )
        };
        let err = boost(&mut io, &mut saved).unwrap_err();
        assert!(err.is_recovery_failed());
        assert!(!io.fail_timing && !io.fail_unblock);
        assert!(saved.unlock_retry_only && !saved.recovery_pending);
        assert_eq!(io.inner.regs[&DISP_FB_LOCK], 0x0f0f_0000);

        boost(&mut io, &mut saved).unwrap();
        assert_eq!(io.inner.regs[&DISP_FB_LOCK], original_lock);
    }

    #[test]
    fn unblock_failure_recovers_state_and_preserves_display_lock() {
        // 1. Boost: both fb_unblock and its retry fail -> P8 restored, lock held,
        //    original lock preserved so retry restores 0x00ff_ffff.
        struct FailUnblockN {
            inner: MockK2200,
            fail_left: usize,
        }
        impl RegisterIo for FailUnblockN {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == DISP_FB_LOCK && value != 0x0f0f_0000 && self.fail_left > 0 {
                    self.fail_left -= 1;
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }

        let mut io = FailUnblockN {
            inner: MockK2200::new_p8(),
            fail_left: 2,
        };
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::RecoveryFailed {
                cause: MclkCause::Register {
                    offset: DISP_FB_LOCK,
                    status: status::GENERIC,
                },
                recovery: MclkCause::Register {
                    offset: DISP_FB_LOCK,
                    status: status::GENERIC,
                },
            }
        );
        assert_eq!(io.inner.regs[&MCLK_SRC_SEL], 0x0000_1111);
        assert_eq!(io.inner.regs[&FBPA_TIMING0], 0x040e_1409);
        assert_eq!(io.inner.regs[&DISP_FB_LOCK], 0x0f0f_0000);
        assert_eq!(saved.disp_fb_lock, 0x00ff_ffff);

        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .expect("retry boost should succeed and restore original display lock");
        assert_eq!(io.inner.regs[&DISP_FB_LOCK], 0x00ff_ffff);

        // 2. Restore: single fb_unblock failure recovers P0 + CFG0 + arbiters and
        //    succeeds on retry without fabricating a recovery error.
        io.fail_left = 1;
        let err_r1 = restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err_r1,
            MclkError::Register {
                offset: DISP_FB_LOCK,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.inner.regs[&MCLK_SRC_SEL] & 0xf, 2);
        assert_eq!(io.inner.regs[&FBPA_ARB_468], 0x0005_0050);
        assert_eq!(io.inner.regs[&FBPA_CFG0], 0x02cf_1800);
        assert_eq!(io.inner.regs[&DISP_FB_LOCK], 0x00ff_ffff);

        // 3. Restore: both fb_unblock and retry fail -> P0 + CFG0 + arbiters
        //    restored, lock held, subsequent retry restores original 0x00ff_ffff.
        io.fail_left = 2;
        let err_r2 = restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err_r2,
            MclkError::RecoveryFailed {
                cause: MclkCause::Register {
                    offset: DISP_FB_LOCK,
                    status: status::GENERIC,
                },
                recovery: MclkCause::Register {
                    offset: DISP_FB_LOCK,
                    status: status::GENERIC,
                },
            }
        );
        assert_eq!(io.inner.regs[&MCLK_SRC_SEL] & 0xf, 2);
        assert_eq!(io.inner.regs[&FBPA_ARB_468], 0x0005_0050);
        assert_eq!(io.inner.regs[&FBPA_CFG0], 0x02cf_1800);
        assert_eq!(io.inner.regs[&DISP_FB_LOCK], 0x0f0f_0000);

        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {})
            .expect("retry restore should succeed and restore original display lock");
        assert_eq!(io.inner.regs[&DISP_FB_LOCK], 0x00ff_ffff);
        assert_eq!(io.inner.regs[&MCLK_SRC_SEL], 0x0000_1111);
    }

    #[test]
    fn fb_block_rejects_disp_fb_lock_pri_fault() {
        let mut io = MockK2200::new_p8();
        let orig_self_ref = io.regs[&FBPA_SELF_REF];
        let orig_refctrl = io.regs[&FBPA_REFCTRL];
        let orig_dram_coeff = io.regs[&DRAMPLL_COEFF];
        io.regs.insert(DISP_FB_LOCK, 0xbadf_5000);

        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::Readback {
                offset: DISP_FB_LOCK,
                value: 0xbadf_5000,
            }
        );
        assert_eq!(io.regs[&FBPA_SELF_REF], orig_self_ref);
        assert_eq!(io.regs[&FBPA_REFCTRL], orig_refctrl);
        assert_eq!(io.regs[&DRAMPLL_COEFF], orig_dram_coeff);
    }

    #[test]
    fn post_sr_rollback_and_restore_recover_distinct_phy_delays() {
        struct FailFirstPostSrTrain {
            inner: MockK2200,
            armed: bool,
            failed: bool,
        }
        impl RegisterIo for FailFirstPostSrTrain {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == FBIO_DELAY_6BC && value == 0x0101_0101 {
                    self.armed = true;
                }
                if self.armed && !self.failed && offset == FBIO_TRAIN_910 {
                    self.failed = true;
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }

        // Subtest A: post-SR training failure during boost rolls back distinct PHY delays & shadow bank.
        let mut io = FailFirstPostSrTrain {
            inner: MockK2200::new_p8(),
            armed: false,
            failed: false,
        };
        io.inner.regs.insert(FBIO_SHADOW_SEL, 0);
        io.inner.regs.insert(FBIO_DELAY_6B8, 0x0203_0405);
        io.inner.regs.insert(FBIO_DELAY_6BC, 0x0607_0809);
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::Register {
                offset: FBIO_TRAIN_910,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.inner.regs[&FBIO_DELAY_6B8], 0x0203_0405);
        assert_eq!(io.inner.regs[&FBIO_DELAY_6BC], 0x0607_0809);
        assert_eq!(io.inner.regs[&FBIO_SHADOW_SEL], 0);
        assert_eq!(io.inner.regs[&MCLK_SRC_SEL], 0x0000_1111);

        // Subtest B: full boost sets 0x0101_0101 in P0; normal restore recovers distinct P8 delays.
        let mut io = MockK2200::new_p8();
        io.regs.insert(FBIO_SHADOW_SEL, 0);
        io.regs.insert(FBIO_DELAY_6B8, 0x0203_0405);
        io.regs.insert(FBIO_DELAY_6BC, 0x0607_0809);
        let mut saved = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .expect("boost");
        assert_eq!(io.regs[&FBIO_DELAY_6B8], 0x0101_0101);
        assert_eq!(io.regs[&FBIO_DELAY_6BC], 0x0101_0101);
        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).expect("restore");
        assert_eq!(io.regs[&FBIO_DELAY_6B8], 0x0203_0405);
        assert_eq!(io.regs[&FBIO_DELAY_6BC], 0x0607_0809);
        assert_eq!(io.regs[&FBIO_SHADOW_SEL], 0);

        // Subtest C: restore failure on 2nd FBIO_DELAY_698 write (after P8 6B8/6BC writes)
        // recovers distinct P0 delays and P0 REFCTRL cleanly; subsequent restore recovers P8.
        let mut io = MockK2200::new_p8();
        io.regs.insert(FBIO_SHADOW_SEL, 0);
        io.regs.insert(FBIO_DELAY_6B8, 0x0203_0405);
        io.regs.insert(FBIO_DELAY_6BC, 0x0607_0809);
        let mut saved = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .expect("boost");
        assert_eq!(io.regs[&FBIO_DELAY_6B8], 0x0101_0101);
        assert_eq!(io.regs[&FBIO_DELAY_6BC], 0x0101_0101);
        assert_eq!(io.regs[&FBPA_REFCTRL], 0x8000_0000);
        io.fail_write = Some((FBIO_DELAY_698, 2, status::GENERIC));
        io.fail_write_matches.clear();
        let err = restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err,
            MclkError::Register {
                offset: FBIO_DELAY_698,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.regs[&FBIO_DELAY_6B8], 0x0101_0101);
        assert_eq!(io.regs[&FBIO_DELAY_6BC], 0x0101_0101);
        assert_eq!(io.regs[&MCLK_SRC_SEL] & 0xf, 2);
        assert_eq!(io.regs[&DISP_FB_LOCK], 0x00ff_ffff);
        assert_eq!(io.regs[&FBPA_REFCTRL], 0x8000_0000);
        io.fail_write = None;
        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).expect("retry restore");
        assert_eq!(io.regs[&FBIO_DELAY_6B8], 0x0203_0405);
        assert_eq!(io.regs[&FBIO_DELAY_6BC], 0x0607_0809);
        assert_eq!(io.regs[&FBIO_SHADOW_SEL], 0);
        assert_eq!(io.regs[&FBPA_REFCTRL], 0x8000_7676);
    }

    #[test]
    fn rejects_pri_fault_word_in_ecc0_during_preflight() {
        let mut io = MockK2200::new_p8();
        io.regs.insert(0x10_ecc0, 0xbadf_5000);
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err,
            MclkError::Readback {
                offset: 0x10_ecc0,
                value: 0xbadf_5000,
            }
        );
        assert!(!saved.captured);
    }

    #[test]
    fn restore_failure_after_refmpll_sync_rolls_back_p0_sync() {
        let mut io = MockK2200::new_p8();
        io.regs.insert(REFMPLL_SYNC, 0x0001_0000);
        let mut saved = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .expect("boost");
        assert_eq!(io.regs[&REFMPLL_SYNC], 0);
        io.fail_write = Some((FBIO_CFG1, 1, status::GENERIC));
        io.fail_write_matches.clear();
        let err = restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err,
            MclkError::Register {
                offset: FBIO_CFG1,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.regs[&REFMPLL_SYNC], 0);
        assert_eq!(io.regs[&MCLK_SRC_SEL] & 0xf, 2);
        io.fail_write = None;
        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).expect("retry restore");
        assert_eq!(io.regs[&REFMPLL_SYNC], 0x0001_0000);
    }

    #[test]
    fn shadow_table_restore_failure_recovers_retryable_p0_and_reports_persistent_failure() {
        let mut io = MockK2200::new_p8();
        io.regs.insert(REFMPLL_SYNC, 0x0001_0000);
        io.regs.insert(0x10_ecc0, 0x1234_5678);
        io.shadow1.insert(0x11_e6a0, 0xaaaa_1111);
        io.shadow2.insert(0x11_e6a0, 0xbbbb_2222);
        let mut saved = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .expect("boost");
        assert_eq!(io.shadow1[&0x11_e6a0], 0x0202_0202);
        assert_eq!(io.shadow2[&0x11_e6a0], 0x0000_0000);
        assert_eq!(io.regs[&0x10_ecc0], 0xffff_ffff);

        // Transient failure during final shadow-bank restore must roll back to retryable P0.
        io.fail_write = Some((0x11_e6a0, 1, status::GENERIC));
        io.fail_write_matches.clear();
        let err = restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).unwrap_err();
        assert!(!err.is_recovery_failed());
        assert_eq!(
            err,
            MclkError::Register {
                offset: 0x11_e6a0,
                status: status::GENERIC,
            }
        );
        assert_eq!(io.regs[&MCLK_SRC_SEL] & 0xf, 2);
        assert_eq!(io.regs[&REFMPLL_SYNC], 0);
        assert_eq!(io.regs[&0x10_ecc0], 0xffff_ffff);
        assert_eq!(io.shadow1[&0x11_e6a0], 0x0202_0202);
        assert_eq!(io.shadow2[&0x11_e6a0], 0x0000_0000);
        let mut scratch = SavedK2200Mclk::EMPTY;
        assert!(matches!(
            boost_gm107_k2200_mclk(
                &mut io,
                K2200_PCI_DEVICE,
                K2200_SUBSYSTEM_ID,
                Gm107MclkTarget::STOCK_P0,
                &mut scratch,
                |_| {},
            ),
            Err(MclkError::UnexpectedState {
                offset: MCLK_SRC_SEL,
                ..
            })
        ));

        // Retry restore succeeds and recovers exact P8 baseline and shadow banks.
        io.fail_write = None;
        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).expect("retry restore");
        assert_eq!(io.regs[&MCLK_SRC_SEL] & 0xf, 1);
        assert_eq!(io.regs[&REFMPLL_SYNC], 0x0001_0000);
        assert_eq!(io.regs[&0x10_ecc0], 0x1234_5678);
        assert_eq!(io.shadow1[&0x11_e6a0], 0xaaaa_1111);
        assert_eq!(io.shadow2[&0x11_e6a0], 0xbbbb_2222);

        // Persistent failure on shadow bank returns RecoveryFailed.
        struct AlwaysFailShadowWrite(MockK2200);
        impl RegisterIo for AlwaysFailShadowWrite {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == 0x11_e6a0 {
                    return Err(status::GENERIC);
                }
                self.0.write32(offset, value)
            }
        }
        let mut io2 = MockK2200::new_p8();
        let mut saved2 = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io2,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved2,
            |_| {},
        )
        .expect("boost2");
        let mut fail_io = AlwaysFailShadowWrite(io2);
        let err = restore_gm107_k2200_mclk(&mut fail_io, &mut saved2, |_| {}).unwrap_err();
        assert!(err.is_recovery_failed());
    }

    #[test]
    fn finalize_recovery_keeps_lock_preserves_terminal_error_and_restores_arbiters_first() {
        // Subtest A: failed 0x10_f160 finalize + failed reapply table write + failed
        // FBIO_SHADOW_SEL restore keeps HELD_LOCK, reports FBIO_SHADOW_SEL as terminal recovery
        // error, and blocks fresh boost from recapturing a corrupted baseline.
        struct FailFinalizeReapply {
            inner: MockK2200,
            f160_failed: bool,
            table_failed: bool,
        }
        impl RegisterIo for FailFinalizeReapply {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if !self.f160_failed && offset == 0x10_f160 {
                    self.f160_failed = true;
                    return Err(status::GENERIC);
                }
                if self.f160_failed && !self.table_failed && offset == 0x11_e6a0 {
                    self.table_failed = true;
                    return Err(status::GENERIC);
                }
                if self.table_failed && offset == FBIO_SHADOW_SEL {
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }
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
        .expect("boost");
        let orig_mode1 = saved.mode1_shadow;
        let mut wrap = FailFinalizeReapply {
            inner: io,
            f160_failed: false,
            table_failed: false,
        };
        let err = restore_gm107_k2200_mclk(&mut wrap, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err,
            MclkError::RecoveryFailed {
                cause: MclkCause::Register {
                    offset: 0x10_f160,
                    status: status::GENERIC,
                },
                recovery: MclkCause::Register {
                    offset: FBIO_SHADOW_SEL,
                    status: status::GENERIC,
                },
            }
        );
        assert!(saved.recovery_pending);
        assert_eq!(wrap.inner.regs[&DISP_FB_LOCK], HELD_LOCK);
        // Simulate P8 clock source with lingering HELD_LOCK: both fresh and same-`saved`
        // boosts must refuse recapture and keep the original P8 shadow snapshot intact.
        wrap.inner.regs.insert(MCLK_SRC_SEL, 0x0000_1111);
        let mut fresh = SavedK2200Mclk::EMPTY;
        let boost_err = boost_gm107_k2200_mclk(
            &mut wrap.inner,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut fresh,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            boost_err,
            MclkError::UnexpectedState {
                offset: DISP_FB_LOCK,
                value: HELD_LOCK,
            }
        );
        let reuse_err = boost_gm107_k2200_mclk(
            &mut wrap.inner,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            reuse_err,
            MclkError::UnexpectedState {
                offset: DISP_FB_LOCK,
                value: HELD_LOCK,
            }
        );
        assert_eq!(saved.mode1_shadow, orig_mode1);

        // Subtest B: failed 0x10_f160 finalize + failed FBPA_ARB_400 write during P0 recovery
        // must withhold framebuffer exclusion (HELD_LOCK stays set).
        struct FailFinalizeArb {
            inner: MockK2200,
            f160_failed: bool,
            arb_failed: bool,
        }
        impl RegisterIo for FailFinalizeArb {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if !self.f160_failed && offset == 0x10_f160 {
                    self.f160_failed = true;
                    return Err(status::GENERIC);
                }
                if self.f160_failed && !self.arb_failed && offset == FBPA_ARB_400 {
                    self.arb_failed = true;
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }
        let mut io2 = MockK2200::new_p8();
        let mut saved2 = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io2,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved2,
            |_| {},
        )
        .expect("boost2");
        let mut wrap2 = FailFinalizeArb {
            inner: io2,
            f160_failed: false,
            arb_failed: false,
        };
        let err2 = restore_gm107_k2200_mclk(&mut wrap2, &mut saved2, |_| {}).unwrap_err();
        assert_eq!(
            err2,
            MclkError::RecoveryFailed {
                cause: MclkCause::Register {
                    offset: 0x10_f160,
                    status: status::GENERIC,
                },
                recovery: MclkCause::Register {
                    offset: FBPA_ARB_400,
                    status: status::GENERIC,
                },
            }
        );
        assert!(saved2.recovery_pending);
        assert_eq!(wrap2.inner.regs[&DISP_FB_LOCK], HELD_LOCK);
    }

    #[test]
    fn restore_arbiter_failure_during_in_sr_recovery_withholds_lock() {
        struct FailDelayThenArb {
            inner: MockK2200,
            delay_failed: bool,
            arb_failed: bool,
        }
        impl RegisterIo for FailDelayThenArb {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if !self.delay_failed && offset == FBIO_DELAY_698 {
                    self.delay_failed = true;
                    return Err(status::GENERIC);
                }
                if self.delay_failed && !self.arb_failed && offset == FBPA_ARB_400 {
                    self.arb_failed = true;
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }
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
        .expect("boost");
        let mut wrap = FailDelayThenArb {
            inner: io,
            delay_failed: false,
            arb_failed: false,
        };
        let err = restore_gm107_k2200_mclk(&mut wrap, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err,
            MclkError::RecoveryFailed {
                cause: MclkCause::Register {
                    offset: FBIO_DELAY_698,
                    status: status::GENERIC,
                },
                recovery: MclkCause::Register {
                    offset: FBPA_ARB_400,
                    status: status::GENERIC,
                },
            }
        );
        assert!(saved.recovery_pending);
        assert_eq!(wrap.inner.regs[&DISP_FB_LOCK], HELD_LOCK);
    }

    #[test]
    fn boost_rejects_zero_ref_coeff_before_touching_hardware() {
        let mut io = MockK2200::new_p8();
        io.regs.insert(REFMPLL_COEFF, 0);
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err, MclkError::InvalidTarget);
        assert!(!saved.captured);
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn capture_shadow_restore_failure_marks_recovery_pending_and_blocks_reboost() {
        struct FailShadowRestore {
            inner: MockK2200,
            shadow_writes: usize,
        }
        impl RegisterIo for FailShadowRestore {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == FBIO_SHADOW_SEL {
                    self.shadow_writes += 1;
                    if self.shadow_writes == 3 {
                        return Err(status::GENERIC);
                    }
                }
                self.inner.write32(offset, value)
            }
        }
        let mut wrap = FailShadowRestore {
            inner: MockK2200::new_p8(),
            shadow_writes: 0,
        };
        let mut saved = SavedK2200Mclk::EMPTY;
        saved.unlock_retry_only = true;
        let err = boost_gm107_k2200_mclk(
            &mut wrap,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert!(err.is_recovery_failed());
        assert!(saved.recovery_pending);
        assert!(!saved.unlock_retry_only);

        let writes_before = wrap.inner.writes;
        let retry = boost_gm107_k2200_mclk(
            &mut wrap.inner,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            retry,
            MclkError::UnexpectedState {
                offset: DISP_FB_LOCK,
                ..
            }
        ));
        assert_eq!(wrap.inner.writes, writes_before);
    }

    #[test]
    fn init_fbpa_tables_recovery_failure_marks_recovery_pending_and_blocks_reboost() {
        struct FailTableInitAndRollback {
            inner: MockK2200,
            f584_writes: usize,
        }
        impl RegisterIo for FailTableInitAndRollback {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == 0x10_f584 {
                    self.f584_writes += 1;
                    return Err(status::GENERIC);
                }
                if offset == 0x11_e67c && self.f584_writes > 0 {
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }
        let mut wrap = FailTableInitAndRollback {
            inner: MockK2200::new_p8(),
            f584_writes: 0,
        };
        let mut saved = SavedK2200Mclk::EMPTY;
        saved.unlock_retry_only = true;
        let err = boost_gm107_k2200_mclk(
            &mut wrap,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert!(err.is_recovery_failed());
        assert!(saved.recovery_pending);
        assert!(!saved.unlock_retry_only);
        let saved_ref = saved.ref_coeff;

        wrap.inner.regs.insert(REFMPLL_COEFF, saved_ref ^ 0x100);
        let writes_before = wrap.inner.writes;
        let retry = boost_gm107_k2200_mclk(
            &mut wrap.inner,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            retry,
            MclkError::UnexpectedState {
                offset: DISP_FB_LOCK,
                ..
            }
        ));
        assert_eq!(saved.ref_coeff, saved_ref);
        assert_eq!(wrap.inner.writes, writes_before);
    }

    #[test]
    fn restore_rejects_recovery_pending_without_recapture_or_writes() {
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
        .expect("boost");
        saved.recovery_pending = true;
        let writes_before = io.writes;
        let err = restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).unwrap_err();
        assert!(matches!(
            err,
            MclkError::UnexpectedState {
                offset: DISP_FB_LOCK,
                ..
            }
        ));
        assert_eq!(io.writes, writes_before);
    }

    #[test]
    fn restore_restores_full_captured_drampll_cfg_clearing_bit31() {
        let mut io = MockK2200::new_p8();
        io.regs.insert(DRAMPLL_CFG, 0x1801_0000);
        let mut saved = SavedK2200Mclk::EMPTY;
        boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .expect("boost");
        assert_eq!(io.regs[&DRAMPLL_CFG] & 0x8000_0000, 0x8000_0000);
        restore_gm107_k2200_mclk(&mut io, &mut saved, |_| {}).expect("restore");
        assert_eq!(io.regs[&DRAMPLL_CFG], 0x1801_0000);
    }

    #[test]
    fn boost_post_sr_and_pre_sr_rollback_keep_fb_lock_on_table_restore_failure() {
        // Post-SR branch: fail FBPA_MR0 right after post_sr_active = true, then fail shadow
        // table restore (MODE1_SHADOW[0].0). Lock must remain held (no unlock write).
        struct FailAfterPostSr {
            inner: MockK2200,
            mr0_failed: bool,
            table_failed: bool,
            unlocks_after_mr0_fail: usize,
        }
        impl RegisterIo for FailAfterPostSr {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if !self.mr0_failed && offset == FBPA_MR0 && value == 0x0000_0f6d {
                    self.mr0_failed = true;
                    return Err(status::GENERIC);
                }
                if self.mr0_failed {
                    if offset == DISP_FB_LOCK && value != HELD_LOCK {
                        self.unlocks_after_mr0_fail += 1;
                    }
                    if !self.table_failed && offset == MODE1_SHADOW[0].0 {
                        self.table_failed = true;
                        return Err(status::GENERIC);
                    }
                }
                self.inner.write32(offset, value)
            }
        }
        let mut io = FailAfterPostSr {
            inner: MockK2200::new_p8(),
            mr0_failed: false,
            table_failed: false,
            unlocks_after_mr0_fail: 0,
        };
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert!(io.mr0_failed);
        assert!(io.table_failed);
        assert_eq!(io.unlocks_after_mr0_fail, 0);
        assert!(matches!(err, MclkError::RecoveryFailed { .. }));
        assert!(saved.recovery_pending);
        assert!(!saved.unlock_retry_only);
        assert_eq!(io.inner.regs[&DISP_FB_LOCK], HELD_LOCK);
    }

    #[test]
    fn boost_post_res_preserves_nested_restore_unlock_retry_only_flag() {
        // Succeed boost up to post_res P0_ARBITER write, fail that write, then let nested
        // restore complete register recovery and fail only its final DISP_FB_LOCK unlock.
        struct FailPostArbAndFinalUnlock {
            inner: MockK2200,
            post_arb_failed: bool,
            fail_unlocks: bool,
        }
        impl RegisterIo for FailPostArbAndFinalUnlock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if !self.post_arb_failed
                    && offset == P0_ARBITER[0].0
                    && value == P0_ARBITER[0].1
                    && self.inner.regs.get(&DISP_FB_LOCK).copied().unwrap_or(0) != HELD_LOCK
                {
                    self.post_arb_failed = true;
                    self.fail_unlocks = true;
                    return Err(status::GENERIC);
                }
                if self.fail_unlocks && offset == DISP_FB_LOCK && value != HELD_LOCK {
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }
        let mut io = FailPostArbAndFinalUnlock {
            inner: MockK2200::new_p8(),
            post_arb_failed: false,
            fail_unlocks: false,
        };
        let mut saved = SavedK2200Mclk::EMPTY;
        let err = boost_gm107_k2200_mclk(
            &mut io,
            K2200_PCI_DEVICE,
            K2200_SUBSYSTEM_ID,
            Gm107MclkTarget::STOCK_P0,
            &mut saved,
            |_| {},
        )
        .unwrap_err();
        assert!(io.post_arb_failed);
        assert!(matches!(err, MclkError::RecoveryFailed { .. }));
        assert!(!saved.recovery_pending);
        assert!(saved.unlock_retry_only);
    }

    #[test]
    fn restore_in_sr_recovery_final_unlock_failure_sets_unlock_retry_only() {
        struct FailDelayThenUnlock {
            inner: MockK2200,
            delay_failed: bool,
        }
        impl RegisterIo for FailDelayThenUnlock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if !self.delay_failed && offset == FBIO_DELAY_698 {
                    self.delay_failed = true;
                    return Err(status::GENERIC);
                }
                if self.delay_failed && offset == DISP_FB_LOCK && value != HELD_LOCK {
                    return Err(status::GENERIC);
                }
                self.inner.write32(offset, value)
            }
        }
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
        .expect("boost");
        let mut wrap = FailDelayThenUnlock {
            inner: io,
            delay_failed: false,
        };
        let err = restore_gm107_k2200_mclk(&mut wrap, &mut saved, |_| {}).unwrap_err();
        assert_eq!(
            err,
            MclkError::RecoveryFailed {
                cause: MclkCause::Register {
                    offset: FBIO_DELAY_698,
                    status: status::GENERIC,
                },
                recovery: MclkCause::Register {
                    offset: DISP_FB_LOCK,
                    status: status::GENERIC,
                },
            }
        );
        assert!(!saved.recovery_pending);
        assert!(saved.unlock_retry_only);
    }
}
