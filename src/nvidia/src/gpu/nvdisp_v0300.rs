//! Pure `#![no_std]` Volta GV100 (`0x140`) NvDisplay `v03_00` Hardware HAL over [`RegisterIo`].
//!
//! Every register address, bitfield, errata sequence, and hidden watermark formula is
//! verified against `[BIN-580]` R580 `nv-kernel.o_binary`:
//! - **Init & SW Cap Mirroring** (`_nv024514rm`, `_nv022951rm`, `_nv024768rm`, `_nv023969rm`)
//! - **Channel Lifecycle** (`Core 0xC37D`, `Win 0xC37E`, `WinIm 0xC37B`, `Curs 0xC37A`:
//!   `_nv022652rm`, `_nv024780rm`, `_nv025146rm`, `_nv040169rm`, `_nv023380rm`)
//! - **PDISP & PMGR Interrupts** (`v03_00`-safe, never touches GA102+ `0x611868` `SEM_WIN`:
//!   `_nv024679rm`, `_nv023442rm`, `_nv023896rm`, `_nv023627rm`, `_nv026403rm`, `_nv037647rm`)
//! - **Supervisor State Machine (`SV1`/`SV2`/`SV3`)** (`_nv024212rm`, `_nv022943rm`)
//! - **GV100 VPLL + `VPLL_CFG2[11]` All-Head Errata & CMGR** (`_nv020582rm`, `_nv020605rm`,
//!   `_nv020859rm`, `_nv021041rm`, `_nv022898rm`)
//! - **IHUB / IMP Mempool & Hidden Critical Watermarks** (`_nv038992rm` `[31:30]` width,
//!   `_nv038811rm` `0x628030/34`, `_nv039033rm`, `_nv039041rm`, `_nv039043rm`)
//! - **SOR / SF DP 1.4 & HDMI 2.0 + Lane 0<->2 Swap & Link Training** (`_nv057062rm`,
//!   `_nv056935rm`, `_nv057084rm`, `_nv056917rm`, `_nv056981rm`, `_nv025750rm`, `_nv056452rm`)

use crate::gpu::bar0_poll::{is_pri_fault_word, poll_until_checked};
use crate::gpu::display::display_channels::{
    nvdisp_user_area, nvdisp_v0300_channel_num, DispChannelClass,
};
use crate::gpu::display::nvdisp_pushbuf::{
    self, HEAD_SET_CONTROL_CURSOR, HEAD_SET_PIXEL_CLOCK_FREQ, HEAD_SET_RASTER_SIZE,
    SOR_PROTOCOL_DP_A, SOR_PROTOCOL_DP_B, SOR_PROTOCOL_DUAL_TMDS, SOR_PROTOCOL_SINGLE_TMDS_A,
    SOR_PROTOCOL_SINGLE_TMDS_B, WIN_OWNER_NONE,
};
use crate::gpu::display_kms::{
    self, HEAD_TIMING_LAST_DATA_BIT, NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE,
    NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE, NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING_BASE,
};
use crate::gpu::dp_aux::{
    dp_aux_read_arch, dp_aux_write_arch, dp_aux_write_arch_tracked, is_cr_done, is_link_trained,
    DpAuxArch,
};
use crate::gpu::nvdisp_instmem::{self, read32_checked, InstMemTarget};
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

const NV_ERR_GPU_IS_LOST: NvStatus = NvStatus(0x0f);
const NV_ERR_INVALID_DATA: NvStatus = NvStatus(0x25);
const NV_ERR_INVALID_STATE: NvStatus = NvStatus(0x40);
const NV_ERR_TIMEOUT: NvStatus = NvStatus(0x65);

/// Hardware limits for Volta GV100 NvDisplay `v03_00`.
pub const GV100_MAX_HEADS: usize = 4;
pub const GV100_MAX_SORS: usize = 4;
pub const GV100_MAX_WINDOWS: usize = 8;
pub const GV100_MAX_PAD_LINKS: usize = 6;
/// Architectural `v03_00` head / SOR / window register array limits.
pub const ARCH_MAX_HEADS: u8 = 8;
pub const ARCH_MAX_SORS: u8 = 8;
pub const ARCH_MAX_WINDOWS: u8 = 32;
pub const MAX_DMA_CHANNEL_INDEX: u32 = 72; // 0x48
pub const MAX_EXCEPT_CHANNEL_INDEX: u32 = 80; // 0x50

/// Polling budget for fast hardware register handshakes (`CHNSTATUS`, `PLL_LOCK`, `UPDATE`, `FLUSH`).
const HW_POLL_LIMIT: u32 = 2_000;

// ============================================================================
// 1. PMC & PDISP / PMGR Interrupt Registers (`[BIN-580]`, `v03_00`-safe)
// ============================================================================

/// Top-level GV100 PMC interrupt control registers (`_nv037647rm`).
pub const NV_PMC_INTR_0: u32 = 0x0000_0100;
pub const NV_PMC_INTR_EN_0: u32 = 0x0000_0140;
pub const NV_PMC_INTR_EN_SET_0: u32 = 0x0000_0160;
pub const NV_PMC_INTR_EN_CLEAR_0: u32 = 0x0000_0180;
/// `NV_PMC_INTR(0)` bit 21 = `PMGR` (DP AUX / HPD / GPIO / I2C — NOT bit 25 `LTC`!).
pub const NV_PMC_INTR_PMGR: u32 = 1 << 21;
/// `NV_PMC_INTR(0)` bit 26 = `PDISP` (Display engine).
pub const NV_PMC_INTR_PDISP: u32 = 1 << 26;

/// PMGR RM AUX interrupt status (W1C) & enable (`_nv026403rm`, 4 bits per AUX port `0..3`).
pub const NV_PMGR_RM_INTR_AUX: u32 = 0x0000_dc60;
pub const NV_PMGR_RM_INTR_EN_AUX: u32 = 0x0000_dc68;

/// PDISP Tier 1 raw W1C event status (`NV_PDISP_FE_EVT_STAT_*`) & `EVT_EN_CLR`/`SET`.
pub const NV_PDISP_FE_EVT_STAT_ERROR_DSC: u32 = 0x0061_1840;
pub const NV_PDISP_FE_EVT_STAT_ERROR_FP16: u32 = 0x0061_1844;
pub const NV_PDISP_FE_EVT_STAT_ERROR_DISP: u32 = 0x0061_1848;
pub const NV_PDISP_FE_EVT_STAT_EXC_WIN: u32 = 0x0061_184c;
pub const NV_PDISP_FE_EVT_STAT_EXC_WINIM: u32 = 0x0061_1850;
pub const NV_PDISP_FE_EVT_STAT_EXC_OTHER: u32 = 0x0061_1854;
pub const NV_PDISP_FE_EVT_STAT_AWAKEN_WIN: u32 = 0x0061_1858;
pub const NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER: u32 = 0x0061_185c;
pub const NV_PDISP_FE_EVT_STAT_CTRL_DISP: u32 = 0x0061_1860;
pub const NV_PDISP_FE_EVT_STAT_OR: u32 = 0x0061_1864;

pub const NV_PDISP_FE_EVT_EN_CLR_HEAD_TIMING_BASE: u32 = 0x0061_1900;
pub const NV_PDISP_FE_EVT_EN_CLR_ERROR_DISP: u32 = 0x0061_1948;
pub const NV_PDISP_FE_EVT_EN_CLR_CTRL_DISP: u32 = 0x0061_1960;
pub const NV_PDISP_FE_EVT_EN_SET_HEAD_TIMING_BASE: u32 = 0x0061_1980;
pub const NV_PDISP_FE_EVT_EN_SET_ERROR_DISP: u32 = 0x0061_19c8;
pub const NV_PDISP_FE_EVT_EN_SET_CTRL_DISP: u32 = 0x0061_19e0;

/// Hidden per-head and FE error diagnostic registers (`[HIDDEN-580]` `_nv023627rm`).
pub const NV_PDISP_FE_ERR_ADDR: u32 = 0x0061_034c;
pub const NV_PDISP_HEAD_ERR_STAT_BASE: u32 = 0x0061_2080;
pub const NV_PDISP_HEAD_STRIDE: u32 = 0x0000_0800;

/// PDISP Tier 2 & 3 RM target masked status, mask, enable & top dispatch (`_nv023442rm`, `_nv024679rm`).
pub const NV_PDISP_FE_RM_INTR_STAT_EXC_WIN: u32 = 0x0061_1c24;
pub const NV_PDISP_FE_RM_INTR_STAT_EXC_WINIM: u32 = 0x0061_1c28;
pub const NV_PDISP_FE_RM_INTR_STAT_EXC_OTHER: u32 = 0x0061_1c2c;
pub const NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP: u32 = 0x0061_1c30;
pub const NV_PDISP_FE_RM_INTR_STAT_OR: u32 = 0x0061_1c34;

pub const NV_PDISP_FE_RM_INTR_MSK_HEAD_TIMING_BASE: u32 = 0x0061_1cc0;
pub const NV_PDISP_FE_RM_INTR_MSK_EXC_WIN: u32 = 0x0061_1ce4;
pub const NV_PDISP_FE_RM_INTR_MSK_EXC_WINIM: u32 = 0x0061_1ce8;
pub const NV_PDISP_FE_RM_INTR_MSK_EXC_OTHER: u32 = 0x0061_1cec;
pub const NV_PDISP_FE_RM_INTR_MSK_CTRL_DISP: u32 = 0x0061_1cf0;
pub const NV_PDISP_FE_RM_INTR_MSK_OR: u32 = 0x0061_1cf4;

pub const NV_PDISP_FE_RM_INTR_EN_EXC_WIN: u32 = 0x0061_1da4;
pub const NV_PDISP_FE_RM_INTR_EN_EXC_WINIM: u32 = 0x0061_1da8;
pub const NV_PDISP_FE_RM_INTR_EN_EXC_OTHER: u32 = 0x0061_1dac;
pub const NV_PDISP_FE_RM_INTR_EN_CTRL_DISP: u32 = 0x0061_1db0;
pub const NV_PDISP_FE_RM_INTR_EN_OR: u32 = 0x0061_1db4;
pub const NV_PDISP_FE_RM_INTR_DISPATCH: u32 = 0x0061_1ec0;

/// `RM_INTR_DISPATCH` (`0x611EC0`) bit positions (`[BIN-580]` `_nv024679rm`).
pub const RM_INTR_DISPATCH_HEAD_MASK: u32 = 0x0000_00ff;
pub const RM_INTR_DISPATCH_EXC_WIN: u32 = 1 << 9;
pub const RM_INTR_DISPATCH_EXC_WINIM: u32 = 1 << 10;
pub const RM_INTR_DISPATCH_EXC_OTHER: u32 = 1 << 11;
pub const RM_INTR_DISPATCH_CTRL_DISP: u32 = 1 << 12;
pub const RM_INTR_DISPATCH_OR: u32 = 1 << 13;

/// `CTRL_DISP` (`0x611860`/`0x611C30`/`0x611DB0`) bitfields (`v03_00` — NO GA102+ bit 9 `WIN_SEM`).
pub const CTRL_DISP_SV1: u32 = 1 << 0;
pub const CTRL_DISP_SV2: u32 = 1 << 1;
pub const CTRL_DISP_SV3: u32 = 1 << 2;
pub const CTRL_DISP_SV_MASK: u32 = CTRL_DISP_SV1 | CTRL_DISP_SV2 | CTRL_DISP_SV3;
pub const CTRL_DISP_VBIOS_RELEASE: u32 = 1 << 3;
pub const CTRL_DISP_SW_GENERIC_A: u32 = 1 << 4;
pub const CTRL_DISP_SW_GENERIC_B: u32 = 1 << 5;
pub const CTRL_DISP_MSF_PIN: u32 = 1 << 6;
pub const CTRL_DISP_EVT_W1C_MASK: u32 = 0x0000_007f;
pub const CTRL_DISP_ERROR: u32 = 1 << 7;
pub const CTRL_DISP_AWAKEN: u32 = 1 << 8;
pub const CTRL_DISP_RM_ENABLE_MASK: u32 = CTRL_DISP_SV_MASK | CTRL_DISP_ERROR | CTRL_DISP_AWAKEN;

// ============================================================================
// 2. HW & SW Capability Registers (`[BIN-580]` `_nv024514rm`, `_nv023969rm`, `_nv024768rm`)
// ============================================================================

pub const NV_PDISP_FE_HW_SYS_CAP: u32 = 0x0061_0060;
pub const NV_PDISP_FE_HW_SYS_CAPB: u32 = 0x0061_0064;
pub const NV_PDISP_FE_MISC_CONFIGA: u32 = 0x0061_0074;
pub const NV_PDISP_FE_LOCK_CAPS: u32 = 0x0061_0078;
pub const FE_LOCK_CAPS_LOCKED: u32 = 1 << 0;

pub const NV_PDISP_FE_SW_SYS_CAP: u32 = 0x0064_0000;
pub const NV_PDISP_FE_SW_SYS_CAPB: u32 = 0x0064_0004;
pub const NV_PDISP_FE_SW_IHUB_COMMON_CAPA: u32 = 0x0064_0010;
pub const NV_PDISP_FE_SW_IHUB_COMMON_CAPE: u32 = 0x0064_0020;
pub const NV_PDISP_FE_SW_IHUB_COMMON_CAPF: u32 = 0x0064_0024;
pub const NV_PDISP_FE_SW_SOR_CAP_BASE: u32 = 0x0064_0144;
pub const NV_PDISP_FE_SW_SOR_CAP_STRIDE: u32 = 8;
/// `[HIDDEN-580]` `_nv024768rm`: `[7:0]` max PCLK in 10 MHz units (default `0x85` = 1330 MHz).
pub const NV_PDISP_FE_SW_HEAD_CLK_CAP_BASE: u32 = 0x0064_05e8;
pub const FE_SW_HEAD_CLK_CAP_DEFAULT: u32 = 0x0000_0085;
/// `_nv024514rm`: `[7:0]` DP max (540 MHz = `0x36`), `[23:16]` TMDS max (600 MHz = `0x3C`).
pub const NV_PDISP_FE_SW_SOR_CLK_CAP_BASE: u32 = 0x0064_0608;
pub const FE_SW_SOR_CLK_CAP_DEFAULT: u32 = 0x003c_0036;
pub const NV_PDISP_RG_HEAD_CLK_CAP_BASE: u32 = 0x0061_63c0;
/// `NV_PDISP_RG_STATUS(head)` (`0x61630C + head * 0x800`, `[BIN-580]` `_nv024334rm`).
pub const NV_PDISP_RG_STATUS_BASE: u32 = 0x0061_630c;
/// `NV_PDISP_RG_STATUS_VBLNK` (bit 21, `[BIN-580]` `_nv024334rm+0xc6`).
pub const RG_STATUS_VBLNK: u32 = 1 << 21;
/// `NV_PDISP_RG_DPCA(head)` (`0x616340 + head * 0x800`, `[BIN-580]` `_nv024334rm`, `_nv040146rm`):
/// `[15:0]` current scanline (`LINE_CNT`), `[31:16]` frame counter (`FRM_CNT`).
pub const NV_PDISP_RG_DPCA_BASE: u32 = 0x0061_6340;

// ============================================================================
// 3. Channel Control, Status, Pushbuffer & Exception Registers (`[BIN-580]`)
// ============================================================================

pub const NV_PDISP_FE_CHNCTL_CORE: u32 = 0x0061_04e0;
pub const NV_PDISP_FE_CHNCTL_WIN_BASE: u32 = 0x0061_04e4;
pub const NV_PDISP_FE_CHNCTL_WINIM_BASE: u32 = 0x0061_0564;
pub const NV_PDISP_FE_CHNCTL_CURS_BASE: u32 = 0x0061_0604;

pub const CHNCTL_ALLOCATION: u32 = 1 << 0;
pub const CHNCTL_CONNECTION: u32 = 1 << 1;
pub const CHNCTL_PUTPTR_WRITE: u32 = 1 << 4;
/// Exact `_nv022652rm+0x384` allocate+connect+putptr enable word (`0x13`).
pub const CHNCTL_ALLOC_CONN_PUT: u32 = CHNCTL_ALLOCATION | CHNCTL_CONNECTION | CHNCTL_PUTPTR_WRITE;
pub const CHNCTL_IGNORE_INTERLOCK: u32 = 1 << 11;
pub const CHNCTL_TRASH_AND_ABORT: u32 = 2 << 13; // 0x4000
/// Exact `_nv040169rm` abort word (`0x4010` = `TRASH_AND_ABORT | PUTPTR_WRITE`).
pub const CHNCTL_TRASH_ABORT_PUT: u32 = CHNCTL_TRASH_AND_ABORT | CHNCTL_PUTPTR_WRITE;
pub const CHNCTL_INTR_DURING_SHTDWN: u32 = 1 << 15;

pub const NV_PDISP_FE_CHNSTATUS_CORE: u32 = 0x0061_0630;
pub const NV_PDISP_FE_CHNSTATUS_WIN_BASE: u32 = 0x0061_0664;
pub const NV_PDISP_FE_CHNSTATUS_WINIM_BASE: u32 = 0x0061_06e4;
pub const NV_PDISP_FE_CHNSTATUS_CURS_BASE: u32 = 0x0061_0784;

pub const CHNSTATUS_STATE_SHIFT: u32 = 16;
pub const CHNSTATUS_CORE_STATE_MASK: u32 = 0x1f;
pub const CHNSTATUS_WIN_STATE_MASK: u32 = 0x0f;
pub const CHNSTATUS_CURS_STATE_MASK: u32 = 0x07;
pub const CHNSTATUS_STATE_DEALLOC: u32 = 0;
pub const CHNSTATUS_CORE_STATE_VBIOS_MIN: u32 = 2;
pub const CHNSTATUS_CORE_STATE_VBIOS_MAX: u32 = 4;
pub const CHNSTATUS_CORE_STATE_EFI_MIN: u32 = 5;
pub const CHNSTATUS_CORE_STATE_EFI_MAX: u32 = 7;
pub const CHNSTATUS_CORE_STATE_IDLE: u32 = 0x0b;
pub const CHNSTATUS_NONCORE_STATE_IDLE: u32 = 0x04;
pub const CHNSTATUS_ERROR_MASK: u32 = 0x00e0_0000; // bits 21..23 (`_nv023627rm`)
pub const CHNSTATUS_METHOD_EXEC: u32 = 1 << 31;

/// Pushbuffer binding bank (`i = 0..=72`, stride `16`, `_nv024780rm` + `_nv025146rm`).
pub const NV_PDISP_FE_PBBASEHI_BASE: u32 = 0x0061_0b20;
pub const NV_PDISP_FE_PBBASE_BASE: u32 = 0x0061_0b24;
pub const NV_PDISP_FE_PBSUBDEV_BASE: u32 = 0x0061_0b28;
pub const NV_PDISP_FE_PBCLIENT_BASE: u32 = 0x0061_0b2c;
pub const NV_PDISP_FE_PB_STRIDE: u32 = 16;

/// Channel exception bank (`i = 0..=80`, stride `12`, `_nv023380rm`).
pub const NV_PDISP_FE_EXCEPT_BASE: u32 = 0x0061_1020;
pub const NV_PDISP_FE_EXCEPTARG_BASE: u32 = 0x0061_1024;
pub const NV_PDISP_FE_EXCEPTERR_BASE: u32 = 0x0061_1028;
pub const NV_PDISP_FE_EXCEPT_STRIDE: u32 = 12;
pub const EXCEPT_RESTART_MODE_SKIP: u32 = 1 << 28;
pub const EXCEPT_RESTART_TRIGGER: u32 = 1 << 31;
pub const EXCEPT_RESTART_SKIP_TRIGGER: u32 = EXCEPT_RESTART_TRIGGER | EXCEPT_RESTART_MODE_SKIP; // 0x9000_0000

/// User-area DMA/PIO control word offsets.
pub const UDISP_DMA_PUT_OFF: u32 = 0x0000;
pub const UDISP_DMA_GET_OFF: u32 = 0x0004;
pub const UDISP_CURS_FREE_OFF: u32 = 0x0008;
pub const UDISP_CURS_FREE_MASK: u32 = 0x3f;
/// Core ASSY (`0x680000`) & ARMED (`0x688000`) readback bases.
pub const CORE_ASSY_BASE: u32 = 0x0068_0000;
pub const CORE_ARMED_BASE: u32 = 0x0068_8000;
/// Window ARMED `SET_CONTEXT_DMA_ISO(0)` base (`0x690A40 + w*0x1000`, `_nv038811rm`).
pub const WIN_ARMED_CTX_DMA_ISO0_BASE: u32 = 0x0069_0a40;
pub const WIN_USER_STRIDE: u32 = 0x0000_1000;

// ============================================================================
// 4. Supervisor Registers (`[BIN-580]` `_nv024212rm`, `_nv022943rm`)
// ============================================================================

pub const NV_PDISP_FE_SUPERVISOR_MAIN: u32 = 0x0061_07a8;
pub const SUPERVISOR_MAIN_MODE_SWITCH: u32 = 1 << 4;
pub const SUPERVISOR_MAIN_SKIP_SECOND_INT: u32 = 1 << 24;
pub const SUPERVISOR_MAIN_SKIP_THIRD_INT: u32 = 1 << 25;
pub const SUPERVISOR_MAIN_RESTART: u32 = 1 << 31;

pub const NV_PDISP_FE_SUPERVISOR_HEAD_BASE: u32 = 0x0061_07ac;
pub const SV_HEAD_WILL_BLANK: u32 = 1 << 8;
pub const SV_HEAD_FORCE_BLANK: u32 = 1 << 9;
pub const SV_HEAD_FORCE_NOBLANK: u32 = 1 << 10;
pub const SV_HEAD_WILL_SHUTDOWN: u32 = 1 << 12;
pub const SV_HEAD_FORCE_SHUTDOWN: u32 = 1 << 13;
pub const SV_HEAD_FORCE_NOSHUTDOWN: u32 = 1 << 14;
pub const SV_HEAD_WILL_CHANGE_VPLL: u32 = 1 << 16;
pub const SV_HEAD_FORCE_CHANGE_VPLL: u32 = 1 << 17;
pub const SV_HEAD_FORCE_NOCHANGE_VPLL: u32 = 1 << 18;
pub const SV_HEAD_FORCE_NOBLANK_WAKEUP: u32 = 1 << 20;
pub const SV_HEAD_FORCE_NOBLANK_SHUTDOWN: u32 = 1 << 21;

// ============================================================================
// 5. VPLL (`[HIDDEN-580]`) & CMGR Registers (`[BIN-580]`)
// ============================================================================

pub const NV_PDISP_FE_CMGR_CLK_RG_BASE: u32 = 0x0061_2200;
pub const CMGR_CLK_RG_DIV_MASK: u32 = 0x0f;
pub const CMGR_CLK_RG_MODE_NORMAL: u32 = 1 << 6; // 0x40
pub const CMGR_CLK_RG_MODE_SAFE: u32 = 2 << 6; // 0x80
pub const CMGR_CLK_RG_MODE_MASK: u32 = 3 << 6;

pub const NV_PDISP_FE_CMGR_CLK_SOR_BASE: u32 = 0x0061_2300;
/// `[HIDDEN-580]` `_nv022898rm`: `0x0` disabled; `0x04 | (link << 3)` enabled (`link = 0..=5`).
pub const NV_PDISP_FE_CMGR_CLK_SOR_CTRL_BASE: u32 = 0x0061_2304;
pub const CMGR_CLK_SOR_CTRL_FDBK_OVR_EN: u32 = 1 << 2; // 0x04
pub const CMGR_CLK_SOR_CTRL_LINK_SHIFT: u32 = 3;
pub const NV_PDISP_FE_CMGR_CLK_LINK_CTRL_BASE: u32 = 0x0061_2308;
pub const NV_PDISP_FE_CMGR_CLK_LINK_STRIDE: u32 = 0x80;
pub const CMGR_CLK_LINK_CTRL_FRONTEND_MASK: u32 = 0x0f;
pub const CMGR_CLK_LINK_CTRL_SECONDARY: u32 = 1 << 4;

/// GV100 VPLL register bank (`0x614128..0x614154 + h*0x800`, `h = 0..4`, `[HIDDEN-580]`).
pub const NV_PDISP_VCLK_REF_SWITCH_BASE: u32 = 0x0061_4128;
pub const VCLK_REF_SWITCH_SRC_SHIFT: u32 = 16;
pub const VCLK_REF_SWITCH_SRC_MASK: u32 = 0x7 << 16;
pub const VCLK_REF_SWITCH_SRC_XTAL: u32 = 1 << 16;

pub const NV_PDISP_VCLK_OUT_BASE: u32 = 0x0061_412c;
pub const VCLK_OUT_ENABLE: u32 = 1 << 0;
pub const VCLK_OUT_VPLL_SEL: u32 = 1 << 8; // 0x100 (`_nv021041rm+0xe5`)

pub const NV_PDISP_VPLL_CFG_BASE: u32 = 0x0061_4140;
pub const VPLL_CFG_ENABLE: u32 = 1 << 0;
pub const VPLL_CFG_SYNC_MODE: u32 = 1 << 3;
pub const VPLL_CFG_PLL_LOCK: u32 = 1 << 17;

pub const NV_PDISP_VPLL_COEFF_BASE: u32 = 0x0061_4144;
pub const NV_PDISP_VPLL_CFG2_BASE: u32 = 0x0061_414c;
pub const VPLL_CFG2_EN_SDM: u32 = 1 << 8;
pub const VPLL_CFG2_EN_SSC: u32 = 1 << 9;
/// `[HIDDEN-580]` `_nv020859rm+0xc8..0x108`: MUST be cleared across ALL heads before VPLL reconfig!
pub const VPLL_CFG2_ERRATA_BIT11: u32 = 1 << 11; // 0x800

pub const NV_PDISP_VPLL_SSD0_BASE: u32 = 0x0061_4150;
pub const NV_PDISP_VPLL_SSD1_BASE: u32 = 0x0061_4154;

/// GV100 XTAL reference frequency in kHz (27 MHz).
pub const VPLL_REF_XTAL_KHZ: u32 = 27_000;
/// Volta VPLL VCO operating envelope in kHz (600 MHz .. 1620 MHz).
const VPLL_VCO_MIN_KHZ: u64 = 600_000;
const VPLL_VCO_MAX_KHZ: u64 = 1_620_000;

// ============================================================================
// 6. IHUB / IMP Mempool & Hidden Watermarks (`[BIN-580]` `_nv038992rm`, `_nv038811rm`)
// ============================================================================

pub const NV_PDISP_FE_IMP_GATE_612078: u32 = 0x0061_2078;
pub const NV_PDISP_IHUB_COMMON_CAPA: u32 = 0x0062_e000;
pub const NV_PDISP_IHUB_COMMON_CAPE: u32 = 0x0062_e010;
pub const NV_PDISP_IHUB_COMMON_CAPF: u32 = 0x0062_e014;
pub const NV_PDISP_IHUB_COMMON_CONFIG_CONTROL: u32 = 0x0062_e018;
pub const IHUB_CONFIG_CONTROL_UPDATE: u32 = 1 << 31;
pub const NV_PDISP_IHUB_COMMON_MISC_CTL: u32 = 0x0062_e024;
pub const IHUB_MISC_CTL_BIT5: u32 = 1 << 5;
pub const IHUB_MISC_CTL_REQ_LIMIT: u32 = 1 << 30;
pub const IHUB_MISC_CTL_FETCH_METER: u32 = 1 << 31;
pub const NV_PDISP_IHUB_COMMON_CONFIG: u32 = 0x0062_e02c;

pub const NV_PDISP_IHUB_WINDOW_POOL_CONFIG_BASE: u32 = 0x0062_8000;
pub const NV_PDISP_IHUB_WINDOW_FETCH_METER_BASE: u32 = 0x0062_8004;
pub const NV_PDISP_IHUB_WINDOW_REQ_LIMIT_BASE: u32 = 0x0062_800c;
/// `[HIDDEN-580]` `_nv038811rm` / `_nv039041rm` critical watermark control (`0x6000_0000` active).
pub const NV_PDISP_IHUB_WINDOW_CRIT_WM_CTL_BASE: u32 = 0x0062_8030;
/// `[HIDDEN-580]` `_nv038811rm` / `_nv039043rm` critical watermark level (`0x1FFF_FFFF` disabled).
pub const NV_PDISP_IHUB_WINDOW_CRIT_WM_BASE: u32 = 0x0062_8034;

pub const NV_PDISP_IHUB_CURS_POOL_CONFIG_BASE: u32 = 0x0062_c000;
pub const NV_PDISP_IHUB_CURS_FETCH_METER_BASE: u32 = 0x0062_c004;
pub const NV_PDISP_IHUB_CURS_REQ_LIMIT_BASE: u32 = 0x0062_c008;
pub const NV_PDISP_IHUB_CURS_CRIT_WM_CTL_BASE: u32 = 0x0062_c030;
pub const NV_PDISP_IHUB_CURS_CRIT_WM_BASE: u32 = 0x0062_c034;
pub const NV_PDISP_IHUB_STRIDE: u32 = 0x0200;

pub const IHUB_POOL_STATUS_PENDING: u32 = 1 << 31;
pub const IHUB_WATERMARK_CTL_ACTIVE: u32 = 0x6000_0000;
pub const IHUB_WATERMARK_DISABLED: u32 = 0x1fff_ffff;
pub const IHUB_CURSOR_DEFAULT_ENTRIES: u16 = 0x0010;
pub const IHUB_WIN_DEFAULT_FETCH_SLOTS: u8 = 15;
pub const IHUB_CURS_DEFAULT_FETCH_SLOTS: u8 = 4;
pub const IHUB_DEFAULT_REQ_LIMIT: u16 = 0x0fff;

// ============================================================================
// 7. SOR & SF DP 1.4 / HDMI 2.0 Registers (`[BIN-580]` + `[HIDDEN-580]`)
// ============================================================================

pub const NV_PDISP_SOR_STRIDE: u32 = 0x0000_0800;
pub const NV_PDISP_SOR_SUBLINK_STRIDE: u32 = 0x0000_0080;
pub const NV_PDISP_SOR_CAP_BASE: u32 = 0x0061_c000;
pub const NV_PDISP_SOR_PWR_BASE: u32 = 0x0061_c004;
pub const NV_PDISP_SOR_TEST_BASE: u32 = 0x0061_c008;
pub const NV_PDISP_SOR_PLL0_BASE: u32 = 0x0061_c00c;
pub const NV_PDISP_SOR_PLL2_BASE: u32 = 0x0061_c014;
pub const NV_PDISP_SOR_SEQ_CTL_BASE: u32 = 0x0061_c030;
pub const NV_PDISP_SOR_LANE_SEQ_CTL_BASE: u32 = 0x0061_c034;
pub const NV_PDISP_SOR_SEQ_INST0_BASE: u32 = 0x0061_c040;
pub const NV_PDISP_SOR_SEQ_INST8_BASE: u32 = 0x0061_c060;
pub const NV_PDISP_SOR_DP_LINKCTL_BASE: u32 = 0x0061_c10c;
pub const NV_PDISP_SOR_DP_TPG_BASE: u32 = 0x0061_c110;
pub const NV_PDISP_SOR_LANE_DRIVE_CURRENT_BASE: u32 = 0x0061_c118;
pub const NV_PDISP_SOR_LANE_PREEMPHASIS_BASE: u32 = 0x0061_c120;
pub const NV_PDISP_SOR_DP_PADCTL_BASE: u32 = 0x0061_c130;
pub const NV_PDISP_SOR_DP_SPARE_BASE: u32 = 0x0061_c140;
pub const NV_PDISP_SOR_DP_PLL_STATUS_BASE: u32 = 0x0061_c144;
pub const NV_PDISP_SOR_PRESHOOT_BASE: u32 = 0x0061_c14c;
pub const NV_PDISP_SOR_PLL4_BASE: u32 = 0x0061_c1b8;
pub const NV_PDISP_SOR_HDMI2_CTRL_BASE: u32 = 0x0061_c5bc;
pub const NV_PDISP_SOR_PROTOCOL_CTRL_BASE: u32 = 0x0061_c5e4;

pub const SOR_PWR_SETTING_NEW: u32 = 1 << 31;
pub const SOR_PLL0_MASK: u32 = 0xf0f0_f0ff;
pub const SOR_PLL0_DEFAULT_BITS: u32 = 0x0505_0300; // `_nv056935rm`
pub const SOR_PLL4_LOCK_BYPASS: u32 = 1 << 13; // 0x2000 (`_nv057084rm`)
pub const SOR_DP_PLL_STATUS_LOCK: u32 = 1 << 0;
pub const SOR_SEQ_INST0_VAL: u32 = 0x0000_8000; // `_nv057062rm`
pub const SOR_SEQ_INST8_VAL: u32 = 0x0002_8000; // `_nv057062rm`
pub const SOR_SEQ_CTL_MASK: u32 = 0xbfff_000f;
pub const SOR_SEQ_CTL_PD_PC_8: u32 = 0x0000_8800;
pub const SOR_LANE_SEQ_CTL_SETTING_NEW: u32 = 1 << 31;
pub const SOR_DP_LINKCTL_ENABLE: u32 = 1 << 0;
pub const SOR_DP_LINKCTL_ENHANCEDFRAME: u32 = 1 << 14;
pub const SOR_DP_LINKCTL_LANECOUNT_SHIFT: u32 = 16;
pub const SOR_DP_LINKCTL_TEARDOWN_MASK: u32 = 0xbf00_fffa; // `_nv025750rm`
pub const SOR_DP_PADCTL_TX_PU_ENABLE: u32 = 1 << 22;
pub const SOR_DP_SPARE_SEQ_ENABLE: u32 = 1 << 0;
pub const SOR_DP_SPARE_PANEL_INTERNAL: u32 = 1 << 1;
pub const SOR_HDMI2_CTRL_SCRAMBLE: u32 = 1 << 0;
pub const SOR_HDMI2_CTRL_CLOCK_MODE_DIV4: u32 = 1 << 1;
pub const SOR_HDMI2_CTRL_SCRAMBLE_AT_LOADV: u32 = 1 << 2;

pub const NV_PDISP_SF_DP_LINKCTL_BASE: u32 = 0x0061_6540;
pub const NV_PDISP_SF_DP_MN_BASE: u32 = 0x0061_654c;
pub const NV_PDISP_SF_DP_CONFIG_BASE: u32 = 0x0061_6550;
pub const NV_PDISP_SF_DP_FLUSH_BASE: u32 = 0x0061_6554;
pub const NV_PDISP_SF_DP_STREAM_CTL_BASE: u32 = 0x0061_6578;
pub const NV_PDISP_SF_DP_STREAM_BW_BASE: u32 = 0x0061_657c;
pub const NV_PDISP_SF_HDMI_CTRL_BASE: u32 = 0x0061_65c0;

pub const SF_DP_LINKCTL_ENABLE: u32 = 1 << 0;
pub const SF_DP_LINKCTL_TUSIZE_SHIFT: u32 = 2;
pub const SF_DP_LINKCTL_ENHANCEDFRAME: u32 = 1 << 14;
pub const SF_DP_LINKCTL_LANECOUNT_SHIFT: u32 = 16;
pub const SF_DP_FLUSH_ENABLE: u32 = 1 << 0;
pub const SF_DP_FLUSH_MODE_IMMEDIATE: u32 = 1 << 1;
pub const SF_DP_FLUSH_CNTL_TRIGGER: u32 = 1 << 2;
pub const SF_HDMI_CTRL_REKEY_DEFAULT: u32 = 0x38;
pub const SF_HDMI_CTRL_MAX_AC_PACKET_DEFAULT: u32 = 0x10 << 16;
pub const SF_HDMI_CTRL_AUDIO: u32 = 1 << 24;
pub const SF_HDMI_CTRL_ENABLE: u32 = 1 << 30;

// ============================================================================
// Private helper utilities
// ============================================================================

fn poll_mask_eq(
    io: &mut impl RegisterIo,
    reg: u32,
    mask: u32,
    expected: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<u32, NvStatus> {
    poll_until_checked(
        HW_POLL_LIMIT,
        10,
        || read32_checked(io, reg),
        |v| (v & mask) == expected,
        delay_us,
    )
}

#[inline]
const fn dp_lane_mask(lane_count: u8) -> u32 {
    match lane_count {
        1 => 0x01,
        2 => 0x03,
        4 => 0x0f,
        _ => 0x00,
    }
}

// ============================================================================
// 8. Init & SW Cap Mirroring (`disp_state_load_v0300` / `disp_state_unload_v0300`)
// ============================================================================

/// Decoded hardware capabilities discovered during [`disp_state_load_v0300`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispCapsV0300 {
    pub head_mask: u8,
    pub sor_mask: u8,
    pub window_mask: u32,
    pub num_heads: u8,
    pub num_sors: u8,
    pub num_windows: u8,
    pub ihub_mempool_entries: u16,
    pub ihub_entry_width_bytes: u16,
    pub ihub_feature_caps: u32,
}

/// Decodes total IHUB mempool entries (`[15:0]`) from `NV_PDISP_IHUB_COMMON_CAPA` (`0x62E000`).
#[inline]
pub const fn ihub_mempool_entries(capa: u32) -> u16 {
    (capa & 0xffff) as u16
}

/// Decodes IHUB mempool entry width in bytes from `NV_PDISP_IHUB_COMMON_CAPA` (`0x62E000`):
/// **`32 << (capa >> 30)`** (`[31:30]` = 32B/64B/128B/256B, `[HIDDEN-580]` `_nv038992rm`).
#[inline]
pub const fn ihub_entry_width_bytes(capa: u32) -> u16 {
    32u16 << ((capa >> 30) & 0x3)
}

/// Computes the `[HIDDEN-580]` `_nv038811rm` IHUB critical watermark level for `entries`:
/// `((entries * 0x2A80 + 0x18F) / 400) & 0x1FFF_FFFF` (`== (entries * 0x2A80).div_ceil(400)`).
#[inline]
pub const fn ihub_critical_watermark_v0300(entries: u16) -> u32 {
    ((entries as u32) * 0x2a80).div_ceil(400) & IHUB_WATERMARK_DISABLED
}

/// Initializes Volta `v03_00` display state: quiesces stale PDISP IRQs, loads display
/// instance memory (when `instmem_pa != 0`), mirrors HW caps (`0x610060/64`, `0x62E000..14`,
/// `0x61C000+s*0x800`) to SW mirrors (`0x640000/04`, `0x640010..24`, `0x640144+s*8`),
/// programs `FE_SW_HEAD_CLK_CAP` (`0x6405E8+h*4`) and `FE_SW_SOR_CLK_CAP` (`0x640608+s*4`),
/// and locks `FE_LOCK_CAPS` (`0x610078[0]`).
///
/// When `instmem_pa != 0`, instance-memory installation runs last via
/// [`nvdisp_instmem::load_instmem_v0300`]: a clean `INST_MEM1` write failure (rollback to
/// `INST_MEM0 = INVALID` confirmed) propagates the raw write error, whereas an unconfirmed
/// invalidation returns `NvStatus::STATE_IN_USE` (or `NV_ERR_GPU_IS_LOST`) so callers know
/// the prior `INST_MEM1` address may still be marked valid in hardware.
pub fn disp_state_load_v0300(
    io: &mut impl RegisterIo,
    instmem_pa: u64,
    instmem_target: InstMemTarget,
) -> Result<DispCapsV0300, NvStatus> {
    if instmem_pa != 0 {
        nvdisp_instmem::validate_instmem_pa(instmem_pa)?;
    }
    let hw_sys_cap = read32_checked(io, NV_PDISP_FE_HW_SYS_CAP)?;
    let hw_sys_capb = read32_checked(io, NV_PDISP_FE_HW_SYS_CAPB)?;
    let misc_a = read32_checked(io, NV_PDISP_FE_MISC_CONFIGA)?;

    let head_mask = (hw_sys_cap & 0xff) as u8;
    let sor_mask = ((hw_sys_cap >> 8) & 0xff) as u8;
    let window_mask = hw_sys_capb;
    let num_heads = ((misc_a & 0xf) as u8)
        .max(head_mask.count_ones() as u8)
        .min(ARCH_MAX_HEADS);
    let num_sors = (((misc_a >> 8) & 0xf) as u8)
        .max(sor_mask.count_ones() as u8)
        .min(ARCH_MAX_SORS);
    let num_windows = (((misc_a >> 20) & 0x3f) as u8)
        .max(window_mask.count_ones() as u8)
        .min(ARCH_MAX_WINDOWS);

    quiesce_pdisp_irqs(io, num_heads)?;

    let ihub_capa = read32_checked(io, NV_PDISP_IHUB_COMMON_CAPA)?;
    let lock_val = read32_checked(io, NV_PDISP_FE_LOCK_CAPS)?;
    if (lock_val & FE_LOCK_CAPS_LOCKED) == 0 {
        io.write32(NV_PDISP_FE_SW_SYS_CAP, hw_sys_cap)?;
        io.write32(NV_PDISP_FE_SW_SYS_CAPB, hw_sys_capb)?;

        // Mirror IHUB_COMMON_CAPA..D (0x62E000..0x62E00C) -> 0x640010..0x64001C
        io.write32(NV_PDISP_FE_SW_IHUB_COMMON_CAPA, ihub_capa)?;
        for idx in 1u32..4 {
            let v = read32_checked(io, NV_PDISP_IHUB_COMMON_CAPA + idx * 4)?;
            io.write32(NV_PDISP_FE_SW_IHUB_COMMON_CAPA + idx * 4, v)?;
        }
        // Mirror hidden IHUB_COMMON_CAPE/F (0x62E010/14) -> 0x640020/24 (`_nv022951rm`)
        let ihub_cape = read32_checked(io, NV_PDISP_IHUB_COMMON_CAPE)?;
        let ihub_capf = read32_checked(io, NV_PDISP_IHUB_COMMON_CAPF)?;
        io.write32(NV_PDISP_FE_SW_IHUB_COMMON_CAPE, ihub_cape)?;
        io.write32(NV_PDISP_FE_SW_IHUB_COMMON_CAPF, ihub_capf)?;

        // Program per-head SW PCLK caps (`0x6405E8 + h*4`, `_nv024768rm`)
        for h in 0..ARCH_MAX_HEADS {
            if ((head_mask >> h) & 1) != 0 {
                let rg_cap = read32_checked(
                    io,
                    NV_PDISP_RG_HEAD_CLK_CAP_BASE + u32::from(h) * NV_PDISP_HEAD_STRIDE,
                )?;
                let sw_clk = if (rg_cap & 0xff) != 0 {
                    rg_cap
                } else {
                    FE_SW_HEAD_CLK_CAP_DEFAULT
                };
                io.write32(NV_PDISP_FE_SW_HEAD_CLK_CAP_BASE + u32::from(h) * 4, sw_clk)?;
            }
        }

        // Mirror per-SOR caps (`0x61C000 + s*0x800` -> `0x640144 + s*8`) and SOR clock caps (`0x640608 + s*4`)
        for s in 0..ARCH_MAX_SORS {
            if ((sor_mask >> s) & 1) != 0 {
                let sor_cap = read32_checked(
                    io,
                    NV_PDISP_SOR_CAP_BASE + u32::from(s) * NV_PDISP_SOR_STRIDE,
                )?;
                io.write32(
                    NV_PDISP_FE_SW_SOR_CAP_BASE + u32::from(s) * NV_PDISP_FE_SW_SOR_CAP_STRIDE,
                    sor_cap,
                )?;
                io.write32(
                    NV_PDISP_FE_SW_SOR_CLK_CAP_BASE + u32::from(s) * 4,
                    FE_SW_SOR_CLK_CAP_DEFAULT,
                )?;
            }
        }

        // Lock SW caps (`_nv023969rm`)
        io.write32(NV_PDISP_FE_LOCK_CAPS, lock_val | FE_LOCK_CAPS_LOCKED)?;
    }

    // Install display instance memory last so any earlier cap read/mirror/lock failure
    // returns without ever publishing `instmem_pa` to hardware.
    if instmem_pa != 0 {
        nvdisp_instmem::load_instmem_v0300(io, instmem_pa, instmem_target)?;
    }

    Ok(DispCapsV0300 {
        head_mask,
        sor_mask,
        window_mask,
        num_heads,
        num_sors,
        num_windows,
        ihub_mempool_entries: ihub_mempool_entries(ihub_capa),
        ihub_entry_width_bytes: ihub_entry_width_bytes(ihub_capa),
        ihub_feature_caps: ihub_capa & 0x0024_0000, // bits 18 & 21 (`_nv038992rm`)
    })
}

/// Quiesces PDISP interrupts, masks PMC PDISP bit 26, and invalidates display instance memory.
/// Callers must deallocate all display channels before calling unload (`_nv025116rm`).
///
/// On a recoverable error from `quiesce_pdisp_irqs` or PMC masking (anything other than
/// `NV_ERR_GPU_IS_LOST`), still attempts the remaining independent teardown steps so display
/// instance memory is invalidated; stops immediately on `NV_ERR_GPU_IS_LOST`. Returns
/// `NV_ERR_GPU_IS_LOST` if any step observed GPU loss, `NvStatus::STATE_IN_USE` if instance-
/// memory invalidation could not be confirmed, or the first recoverable IRQ/PMC error.
pub fn disp_state_unload_v0300(io: &mut impl RegisterIo, num_heads: u8) -> Result<(), NvStatus> {
    let irq_res = quiesce_pdisp_irqs(io, num_heads);
    if irq_res == Err(NV_ERR_GPU_IS_LOST) {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    let pmc_res = io.write32(NV_PMC_INTR_EN_CLEAR_0, NV_PMC_INTR_PDISP);
    if pmc_res == Err(NV_ERR_GPU_IS_LOST) {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    let inst_res = nvdisp_instmem::unload_instmem_v0300(io);
    if inst_res == Err(NV_ERR_GPU_IS_LOST) {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    if inst_res.is_err() {
        return Err(NvStatus::STATE_IN_USE);
    }
    irq_res.and(pmc_res)
}

// ============================================================================
// 9. Channel Lifecycle (`Core 0xC37D`, `Win 0xC37E`, `WinIm 0xC37B`, `Curs 0xC37A`)
// ============================================================================

/// Identifies one NvDisplay `v03_00` hardware channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispChannelId {
    Core,
    Window(u8),
    WindowImm(u8),
    CursorImm(u8),
}

impl DispChannelId {
    /// Returns the `[BIN-580]` `_nv040100rm` channel number (`Core=0`, `Win=1+w`, `WinIm=33+w`, `Curs=73+h`).
    pub const fn channel_num(self) -> Result<u32, NvStatus> {
        let (cls, inst) = match self {
            Self::Core => (DispChannelClass::Core, 0),
            Self::Window(w) => (DispChannelClass::Window, w as u32),
            Self::WindowImm(w) => (DispChannelClass::WindowImm, w as u32),
            Self::CursorImm(h) => (DispChannelClass::CursorImm, h as u32),
        };
        match nvdisp_v0300_channel_num(cls, inst, 0xff, 0xffff_ffff) {
            Ok(n) => Ok(n),
            Err(st) => Err(NvStatus(st)),
        }
    }

    /// Returns the BAR0 User Area base offset (`0x680000`, `0x690000+w*0x1000`, `0x6B0000+w*0x1000`, `0x6D8000+h*0x1000`).
    pub const fn user_area_base(self) -> Result<u32, NvStatus> {
        let chn = match self.channel_num() {
            Ok(n) => n,
            Err(e) => return Err(e),
        };
        let cls = match self {
            Self::Core => DispChannelClass::Core,
            Self::Window(_) => DispChannelClass::Window,
            Self::WindowImm(_) => DispChannelClass::WindowImm,
            Self::CursorImm(_) => DispChannelClass::CursorImm,
        };
        Ok(nvdisp_user_area(cls, chn).offset)
    }

    /// Returns `NV_PDISP_FE_CHNCTL_*` register offset for this channel.
    pub const fn chnctl_reg(self) -> Result<u32, NvStatus> {
        match self {
            Self::Core => Ok(NV_PDISP_FE_CHNCTL_CORE),
            Self::Window(w) if w < ARCH_MAX_WINDOWS => {
                Ok(NV_PDISP_FE_CHNCTL_WIN_BASE + (w as u32) * 4)
            }
            Self::WindowImm(w) if w < ARCH_MAX_WINDOWS => {
                Ok(NV_PDISP_FE_CHNCTL_WINIM_BASE + (w as u32) * 4)
            }
            Self::CursorImm(h) if h < ARCH_MAX_HEADS => {
                Ok(NV_PDISP_FE_CHNCTL_CURS_BASE + (h as u32) * 4)
            }
            _ => Err(NvStatus::INVALID_ARGUMENT),
        }
    }

    /// Returns `NV_PDISP_FE_CHNSTATUS_*` register offset for this channel.
    pub const fn chnstatus_reg(self) -> Result<u32, NvStatus> {
        match self {
            Self::Core => Ok(NV_PDISP_FE_CHNSTATUS_CORE),
            Self::Window(w) if w < ARCH_MAX_WINDOWS => {
                Ok(NV_PDISP_FE_CHNSTATUS_WIN_BASE + (w as u32) * 4)
            }
            Self::WindowImm(w) if w < ARCH_MAX_WINDOWS => {
                Ok(NV_PDISP_FE_CHNSTATUS_WINIM_BASE + (w as u32) * 4)
            }
            Self::CursorImm(h) if h < ARCH_MAX_HEADS => {
                Ok(NV_PDISP_FE_CHNSTATUS_CURS_BASE + (h as u32) * 4)
            }
            _ => Err(NvStatus::INVALID_ARGUMENT),
        }
    }

    /// Extracts the `STATE` bitfield from a raw `CHNSTATUS` read.
    #[inline]
    pub const fn state_from_status(self, status: u32) -> u32 {
        let shifted = status >> CHNSTATUS_STATE_SHIFT;
        match self {
            Self::Core => shifted & CHNSTATUS_CORE_STATE_MASK,
            Self::Window(_) | Self::WindowImm(_) => shifted & CHNSTATUS_WIN_STATE_MASK,
            Self::CursorImm(_) => shifted & CHNSTATUS_CURS_STATE_MASK,
        }
    }

    /// Returns the `IDLE` state value (`0xB` for Core, `0x4` for Window/WindowImm/CursorImm).
    #[inline]
    pub const fn idle_state(self) -> u32 {
        match self {
            Self::Core => CHNSTATUS_CORE_STATE_IDLE,
            Self::Window(_) | Self::WindowImm(_) | Self::CursorImm(_) => {
                CHNSTATUS_NONCORE_STATE_IDLE
            }
        }
    }

    #[inline]
    pub const fn is_dma(self) -> bool {
        !matches!(self, Self::CursorImm(_))
    }
}

/// Parameters for allocating and connecting a DMA display channel (`Core`, `Window`, `WindowImm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaChannelAllocConfig {
    pub channel: DispChannelId,
    pub pb_pa: u64,
    pub pb_target: InstMemTarget,
    pub client_id: u32,
    pub subdev_mask: u32,
    pub intr_during_shutdown: bool,
}

/// Decoded hardware exception info read by [`clear_channel_exception`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelExceptionInfo {
    pub channel_num: u32,
    pub method_offset: u16,
    pub reason: u8,
    pub arg: u32,
    pub err_code: u32,
    /// Non-`None` when `EVT_STAT_EXC_*` was already W1C-cleared but the subsequent
    /// `EXCEPT_RESTART_SKIP_TRIGGER` write or completion poll failed; preserves the
    /// captured exception details so recovery can still act on this channel.
    pub restart_error: Option<NvStatus>,
}

fn wait_channel_state(
    io: &mut impl RegisterIo,
    channel: DispChannelId,
    target_state: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let status_reg = channel.chnstatus_reg()?;
    poll_until_checked(
        HW_POLL_LIMIT,
        10,
        || read32_checked(io, status_reg),
        |st| channel.state_from_status(st) == target_state,
        delay_us,
    )
    .map(|_| ())
}

fn rollback_failed_channel_alloc(
    io: &mut impl RegisterIo,
    channel: DispChannelId,
    err: NvStatus,
    delay_us: &mut impl FnMut(u32),
) -> NvStatus {
    if err == NV_ERR_GPU_IS_LOST {
        return NV_ERR_GPU_IS_LOST;
    }
    match free_channel(io, channel, delay_us) {
        Ok(()) => {
            // Channel is confirmed back in DEALLOC; caller may release the pushbuffer or retry.
            err
        }
        Err(NV_ERR_GPU_IS_LOST) => NV_ERR_GPU_IS_LOST,
        Err(_) => {
            // Teardown could not be confirmed: signal STATE_IN_USE so the caller retains the
            // pushbuffer until `free_channel` or device recovery completes.
            NvStatus::STATE_IN_USE
        }
    }
}

/// Allocates and connects a `v03_00` DMA display channel (`Core`, `Window(w)`, `WindowImm(w)`)
/// per `[BIN-580]` `_nv022652rm`, `_nv024780rm`, and `_nv025146rm`.
///
/// For `Core`, cleanly performs UEFI/VBIOS takeover when `CHNSTATUS_CORE.STATE` is in
/// `VBIOS (2..=4)` or `EFI (5..=7)` before binding the new pushbuffer.
///
/// On failure after `CHNCTL` allocation is issued, attempts [`free_channel`] rollback:
/// if rollback confirms `DEALLOC`, returns the original error; if teardown cannot be
/// confirmed, returns `NvStatus::STATE_IN_USE` (or `NV_ERR_GPU_IS_LOST`) so the caller
/// knows the channel may still reference `pb_pa`.
pub fn alloc_dma_channel(
    io: &mut impl RegisterIo,
    cfg: &DmaChannelAllocConfig,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    if !cfg.channel.is_dma()
        || cfg.pb_pa == 0
        || (cfg.pb_pa & 0xfff) != 0
        || (cfg.pb_pa >> 40) > 0x7f
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let chn = cfg.channel.channel_num()?;
    if chn > MAX_DMA_CHANNEL_INDEX {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let ctl_reg = cfg.channel.chnctl_reg()?;
    let status_reg = cfg.channel.chnstatus_reg()?;
    let user_base = cfg.channel.user_area_base()?;

    let cur_state = cfg
        .channel
        .state_from_status(read32_checked(io, status_reg)?);
    if cur_state != CHNSTATUS_STATE_DEALLOC {
        let is_core_firmware = matches!(cfg.channel, DispChannelId::Core)
            && ((CHNSTATUS_CORE_STATE_VBIOS_MIN..=CHNSTATUS_CORE_STATE_VBIOS_MAX)
                .contains(&cur_state)
                || (CHNSTATUS_CORE_STATE_EFI_MIN..=CHNSTATUS_CORE_STATE_EFI_MAX)
                    .contains(&cur_state));
        if !is_core_firmware {
            return Err(NvStatus::STATE_IN_USE);
        }
        // Clean UEFI / VBIOS Core channel takeover (`_nv022652rm+0x57a` checks states 5/6/7).
        io.write32(ctl_reg, 0)?;
        match wait_channel_state(io, cfg.channel, CHNSTATUS_STATE_DEALLOC, delay_us) {
            Ok(()) => {}
            Err(NV_ERR_TIMEOUT) => {
                io.write32(ctl_reg, CHNCTL_TRASH_ABORT_PUT | CHNCTL_IGNORE_INTERLOCK)?;
                io.write32(ctl_reg, 0)?;
                wait_channel_state(io, cfg.channel, CHNSTATUS_STATE_DEALLOC, delay_us)?;
            }
            Err(e) => return Err(e),
        }
    }

    // Exact `_nv024780rm` + `_nv025146rm` pushbuffer register programming order.
    let pb_off = chn * NV_PDISP_FE_PB_STRIDE;
    let pb_base = (((cfg.pb_pa >> 12) << 4) as u32) | cfg.pb_target.raw();
    let pb_base_hi = ((cfg.pb_pa >> 40) as u32) & 0x7f;
    let subdev = if cfg.subdev_mask == 0 {
        1
    } else {
        cfg.subdev_mask & 0xfff
    };
    io.write32(NV_PDISP_FE_PBBASE_BASE + pb_off, pb_base)?;
    io.write32(NV_PDISP_FE_PBBASEHI_BASE + pb_off, pb_base_hi)?;
    io.write32(NV_PDISP_FE_PBSUBDEV_BASE + pb_off, subdev)?;
    io.write32(NV_PDISP_FE_PBCLIENT_BASE + pb_off, cfg.client_id & 0x3fff)?;

    // `_nv022652rm+0x384`: ALLOC | CONN | PUTPTR_WRITE (`0x13`), optional INTR_DURING_SHTDWN on Core.
    let mut ctl = CHNCTL_ALLOC_CONN_PUT;
    if matches!(cfg.channel, DispChannelId::Core) && cfg.intr_during_shutdown {
        ctl |= CHNCTL_INTR_DURING_SHTDWN;
    }
    io.write32(ctl_reg, ctl)?;
    if let Err(e) = wait_channel_state(io, cfg.channel, cfg.channel.idle_state(), delay_us)
        .and_then(|()| io.write32(user_base + UDISP_DMA_PUT_OFF, 0))
    {
        return Err(rollback_failed_channel_alloc(io, cfg.channel, e, delay_us));
    }
    Ok(())
}

/// Allocates a PIO `CursorImm(head)` (`0xC37A`) channel and waits until `STATE == 4 (IDLE)`.
///
/// On wait failure after issuing `CHNCTL_ALLOCATION`, rolls back via [`free_channel`] and
/// returns `NvStatus::STATE_IN_USE` if `DEALLOC` cannot be confirmed.
pub fn alloc_cursor_channel(
    io: &mut impl RegisterIo,
    head: u8,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let channel = DispChannelId::CursorImm(head);
    let ctl_reg = channel.chnctl_reg()?;
    let status_reg = channel.chnstatus_reg()?;
    let cur_state = channel.state_from_status(read32_checked(io, status_reg)?);
    if cur_state != CHNSTATUS_STATE_DEALLOC {
        return Err(NvStatus::STATE_IN_USE);
    }
    io.write32(ctl_reg, CHNCTL_ALLOCATION)?;
    if let Err(e) = wait_channel_state(io, channel, CHNSTATUS_NONCORE_STATE_IDLE, delay_us) {
        return Err(rollback_failed_channel_alloc(io, channel, e, delay_us));
    }
    Ok(())
}

/// Checks whether `channel` is currently idle.
///
/// - DMA channels (`Core`, `Window`, `WindowImm`): `GET == expected_put`, `STATE == IDLE`,
///   and `METHOD_EXEC == 0`.
/// - PIO `CursorImm`: `STATE == 4 (IDLE)`, `METHOD_EXEC == 0`, and `(FREE & 0x3F) >= min_cursor_free`.
pub fn is_channel_idle(
    io: &mut impl RegisterIo,
    channel: DispChannelId,
    expected_put: u32,
    min_cursor_free: u32,
) -> Result<bool, NvStatus> {
    let status_reg = channel.chnstatus_reg()?;
    let user_base = channel.user_area_base()?;
    let status = read32_checked(io, status_reg)?;
    if channel.state_from_status(status) != channel.idle_state()
        || (status & CHNSTATUS_METHOD_EXEC) != 0
    {
        return Ok(false);
    }
    if channel.is_dma() {
        let get = read32_checked(io, user_base + UDISP_DMA_GET_OFF)?;
        Ok(get == expected_put)
    } else {
        let free = read32_checked(io, user_base + UDISP_CURS_FREE_OFF)? & UDISP_CURS_FREE_MASK;
        Ok(free >= min_cursor_free)
    }
}

/// Writes `EXCEPT_RESTART_SKIP_TRIGGER` (`0x9000_0000`) for `channel_num`
/// (`0..=MAX_EXCEPT_CHANNEL_INDEX`) and polls `EXCEPT_RESTART_TRIGGER` until cleared,
/// without modifying `EVT_STAT_EXC_*`.
///
/// Any non-`NV_ERR_GPU_IS_LOST` poll/read error *after* the `SKIP` trigger write succeeded is
/// reported as `Err(NV_ERR_TIMEOUT)` (submitted-but-unconfirmed) so callers never re-issue a
/// second `EXCEPT_RESTART_SKIP_TRIGGER` to a channel that may already have resumed.
pub fn retry_channel_exception_restart(
    io: &mut impl RegisterIo,
    channel_num: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    if channel_num > MAX_EXCEPT_CHANNEL_INDEX {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let off = channel_num * NV_PDISP_FE_EXCEPT_STRIDE;
    io.write32(NV_PDISP_FE_EXCEPT_BASE + off, EXCEPT_RESTART_SKIP_TRIGGER)?;
    if let Err(st) = poll_mask_eq(
        io,
        NV_PDISP_FE_EXCEPT_BASE + off,
        EXCEPT_RESTART_TRIGGER,
        0,
        delay_us,
    ) {
        return Err(if st == NV_ERR_GPU_IS_LOST {
            NV_ERR_GPU_IS_LOST
        } else {
            NV_ERR_TIMEOUT
        });
    }
    Ok(())
}

/// Captures exception diagnostics from `NV_PDISP_FE_EXCEPT/ARG/ERR(chn)` (`0x611020 + i*12`),
/// W1C clears `EVT_STAT_EXC_*`, and restarts the channel with `SKIP` (`0x9000_0000`, `_nv023380rm`).
pub fn clear_channel_exception(
    io: &mut impl RegisterIo,
    channel: DispChannelId,
    delay_us: &mut impl FnMut(u32),
) -> Result<ChannelExceptionInfo, NvStatus> {
    let chn = channel.channel_num()?;
    if chn > MAX_EXCEPT_CHANNEL_INDEX {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let off = chn * NV_PDISP_FE_EXCEPT_STRIDE;
    // Detect GPU-lost via NV_PDISP_FE_EXCEPT; EXCEPTARG and EXCEPTERR can legitimately hold
    // 0xFFFF_FFFF payload / upper unused bits and must not trigger the all-ones sentinel.
    let exc = read32_checked(io, NV_PDISP_FE_EXCEPT_BASE + off)?;
    let arg = io.read32(NV_PDISP_FE_EXCEPTARG_BASE + off)?;
    let err_code = io.read32(NV_PDISP_FE_EXCEPTERR_BASE + off)? & 0x00ff_ffff;

    match channel {
        DispChannelId::Core => io.write32(NV_PDISP_FE_EVT_STAT_EXC_OTHER, 1 << 0)?,
        DispChannelId::Window(w) => io.write32(NV_PDISP_FE_EVT_STAT_EXC_WIN, 1u32 << w)?,
        DispChannelId::WindowImm(w) => io.write32(NV_PDISP_FE_EVT_STAT_EXC_WINIM, 1u32 << w)?,
        DispChannelId::CursorImm(h) => {
            io.write32(NV_PDISP_FE_EVT_STAT_EXC_OTHER, 1u32 << (16 + u32::from(h)))?
        }
    }

    let restart_error = retry_channel_exception_restart(io, chn, delay_us).err();

    Ok(ChannelExceptionInfo {
        channel_num: chn,
        method_offset: (exc & 0x0fff) as u16,
        reason: ((exc >> 12) & 0x7) as u8,
        arg,
        err_code,
        restart_error,
    })
}

/// Gracefully idles and deallocates `channel`, falling back to `TRASH_AND_ABORT` (`0x4010`,
/// `_nv040169rm`) if the channel fails to reach `IDLE` within the timeout budget.
pub fn free_channel(
    io: &mut impl RegisterIo,
    channel: DispChannelId,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let ctl_reg = channel.chnctl_reg()?;
    let status_reg = channel.chnstatus_reg()?;
    let cur_state = channel.state_from_status(read32_checked(io, status_reg)?);
    if cur_state == CHNSTATUS_STATE_DEALLOC {
        return Ok(());
    }
    match wait_channel_state(io, channel, channel.idle_state(), delay_us) {
        Ok(()) => {}
        Err(NV_ERR_TIMEOUT) => {
            let abort_val = if channel.is_dma() {
                CHNCTL_TRASH_ABORT_PUT | CHNCTL_IGNORE_INTERLOCK
            } else {
                CHNCTL_TRASH_AND_ABORT | CHNCTL_IGNORE_INTERLOCK
            };
            io.write32(ctl_reg, abort_val)?;
        }
        Err(e) => return Err(e),
    }
    io.write32(ctl_reg, 0)?;
    wait_channel_state(io, channel, CHNSTATUS_STATE_DEALLOC, delay_us)
}

// ============================================================================
// 10. PDISP & PMGR Interrupt Helpers (`v03_00`-safe)
// ============================================================================

/// Structured PDISP interrupt summary returned by [`read_and_ack_pdisp_intr`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PdispIntrStatus {
    pub dispatch_raw: u32,
    pub head_timing: [u32; GV100_MAX_HEADS],
    pub vblank_head_mask: u8,
    pub sv_mask: u8,
    pub ctrl_disp: u32,
    pub exc_win: u32,
    pub exc_winim: u32,
    pub exc_other: u32,
    pub awaken_win: u32,
    pub awaken_other: u32,
    pub error_disp: u32,
    pub error_fp16: u32,
    pub head_errors: [u32; GV100_MAX_HEADS],
    pub fe_err_addr: u32,
    pub or_mask: u32,
    /// `true` when at least one hardware interrupt status bit (head timing, exceptions,
    /// supervisor/control, disp/FP16/head errors, awaken, or OR) was W1C-acknowledged.
    pub any_acked: bool,
    /// Non-`None` when a register error occurred *after* at least one hardware event had
    /// already been W1C-acknowledged; all acknowledged work is preserved in the fields above.
    pub partial_error: Option<NvStatus>,
}

/// Structured PMGR RM AUX interrupt summary returned by [`read_and_ack_pmgr_aux_intr`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PmgrAuxIntrStatus {
    pub raw: u32,
    pub plug_mask: u8,
    pub unplug_mask: u8,
    pub irq_mask: u8,
    pub aux_done_mask: u8,
}

/// Enables head vblank (`LAST_DATA`, bit 1) interrupt for `head` (`0..4`), ensuring
/// `EVT_EN_SET` (`0x611980+h*4`) and `RM_INTR_MSK` (`0x611CC0+h*4`) route bit 1 to RM
/// before delegating to [`display_kms::set_head_vblank_irq`] (`0x611D80+h*4`).
pub fn enable_head_vblank(io: &mut impl RegisterIo, head: u8) -> Result<(), NvStatus> {
    if head >= GV100_MAX_HEADS as u8 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let off = u32::from(head) * 4;
    io.write32(
        NV_PDISP_FE_EVT_EN_SET_HEAD_TIMING_BASE + off,
        HEAD_TIMING_LAST_DATA_BIT,
    )?;
    let msk = read32_checked(io, NV_PDISP_FE_RM_INTR_MSK_HEAD_TIMING_BASE + off)?;
    io.write32(
        NV_PDISP_FE_RM_INTR_MSK_HEAD_TIMING_BASE + off,
        msk | HEAD_TIMING_LAST_DATA_BIT,
    )?;
    display_kms::set_head_vblank_irq(io, head, true)
}

/// Disables head vblank (`LAST_DATA`, bit 1) interrupt for `head` (`0..4`).
pub fn disable_head_vblank(io: &mut impl RegisterIo, head: u8) -> Result<(), NvStatus> {
    display_kms::set_head_vblank_irq(io, head, false)
}

/// Enables `SV1`/`SV2`/`SV3`, `ERROR`, `AWAKEN`, and channel exception interrupts on RM,
/// and sets `NV_PMC_INTR_EN_SET(0)` bit 26 (`NV_PMC_INTR_PDISP`).
pub fn enable_supervisor_and_exception_irqs(
    io: &mut impl RegisterIo,
    window_mask: u32,
    head_mask: u8,
) -> Result<(), NvStatus> {
    // W1C clear pending SV / exception events before enabling.
    io.write32(NV_PDISP_FE_EVT_STAT_CTRL_DISP, CTRL_DISP_SV_MASK)?;
    io.write32(NV_PDISP_FE_EVT_STAT_EXC_WIN, window_mask)?;
    io.write32(NV_PDISP_FE_EVT_STAT_EXC_WINIM, window_mask)?;
    let exc_other_mask = 0x1 | (u32::from(head_mask) << 16);
    io.write32(NV_PDISP_FE_EVT_STAT_EXC_OTHER, exc_other_mask)?;

    io.write32(NV_PDISP_FE_EVT_EN_SET_CTRL_DISP, CTRL_DISP_SV_MASK)?;
    let ctrl_msk = read32_checked(io, NV_PDISP_FE_RM_INTR_MSK_CTRL_DISP)?;
    io.write32(
        NV_PDISP_FE_RM_INTR_MSK_CTRL_DISP,
        ctrl_msk | CTRL_DISP_RM_ENABLE_MASK,
    )?;
    let ctrl_en = read32_checked(io, NV_PDISP_FE_RM_INTR_EN_CTRL_DISP)?;
    io.write32(
        NV_PDISP_FE_RM_INTR_EN_CTRL_DISP,
        ctrl_en | CTRL_DISP_RM_ENABLE_MASK,
    )?;

    let exc_other_en = read32_checked(io, NV_PDISP_FE_RM_INTR_EN_EXC_OTHER)?;
    io.write32(
        NV_PDISP_FE_RM_INTR_EN_EXC_OTHER,
        exc_other_en | exc_other_mask,
    )?;
    let exc_win_en = read32_checked(io, NV_PDISP_FE_RM_INTR_EN_EXC_WIN)?;
    io.write32(NV_PDISP_FE_RM_INTR_EN_EXC_WIN, exc_win_en | window_mask)?;
    let exc_winim_en = read32_checked(io, NV_PDISP_FE_RM_INTR_EN_EXC_WINIM)?;
    io.write32(NV_PDISP_FE_RM_INTR_EN_EXC_WINIM, exc_winim_en | window_mask)?;

    io.write32(NV_PMC_INTR_EN_SET_0, NV_PMC_INTR_PDISP)
}

/// Quiesces all PDISP RM interrupts and clears raw event enables per `[BIN-580]` `_nv023896rm`.
pub fn quiesce_pdisp_irqs(io: &mut impl RegisterIo, num_heads: u8) -> Result<(), NvStatus> {
    let heads = num_heads.min(ARCH_MAX_HEADS);
    for h in 0..heads {
        let off = u32::from(h) * 4;
        io.write32(NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE + off, 0)?;
        io.write32(NV_PDISP_FE_EVT_EN_CLR_HEAD_TIMING_BASE + off, u32::MAX)?;
    }
    io.write32(NV_PDISP_FE_RM_INTR_EN_CTRL_DISP, 0)?;
    io.write32(NV_PDISP_FE_RM_INTR_EN_EXC_WIN, 0)?;
    io.write32(NV_PDISP_FE_RM_INTR_EN_EXC_WINIM, 0)?;
    io.write32(NV_PDISP_FE_RM_INTR_EN_EXC_OTHER, 0)?;
    io.write32(NV_PDISP_FE_RM_INTR_EN_OR, 0)?;
    io.write32(NV_PDISP_FE_EVT_EN_CLR_CTRL_DISP, u32::MAX)?;
    io.write32(NV_PDISP_FE_EVT_STAT_ERROR_DISP, u32::MAX)
}

fn collect_pdisp_intr_events(
    io: &mut impl RegisterIo,
    disp: u32,
    heads: usize,
    out: &mut PdispIntrStatus,
    any_acked: &mut bool,
) -> Result<(), NvStatus> {
    for h in 0..heads {
        if (disp & (1u32 << h)) != 0 {
            let off = (h as u32) * 4;
            let st = read32_checked(io, NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING_BASE + off)?;
            if st != 0 {
                io.write32(NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE + off, st)?;
                *any_acked = true;
                out.head_timing[h] = st;
                if (st & HEAD_TIMING_LAST_DATA_BIT) != 0 {
                    out.vblank_head_mask |= 1u8 << h;
                }
            }
        }
    }

    if (disp & RM_INTR_DISPATCH_EXC_WIN) != 0 {
        let v = read32_checked(io, NV_PDISP_FE_RM_INTR_STAT_EXC_WIN)?;
        if v != 0 {
            io.write32(NV_PDISP_FE_EVT_STAT_EXC_WIN, v)?;
            *any_acked = true;
            out.exc_win = v;
        }
    }
    if (disp & RM_INTR_DISPATCH_EXC_WINIM) != 0 {
        let v = read32_checked(io, NV_PDISP_FE_RM_INTR_STAT_EXC_WINIM)?;
        if v != 0 {
            io.write32(NV_PDISP_FE_EVT_STAT_EXC_WINIM, v)?;
            *any_acked = true;
            out.exc_winim = v;
        }
    }
    if (disp & RM_INTR_DISPATCH_EXC_OTHER) != 0 {
        let v = read32_checked(io, NV_PDISP_FE_RM_INTR_STAT_EXC_OTHER)?;
        if v != 0 {
            io.write32(NV_PDISP_FE_EVT_STAT_EXC_OTHER, v)?;
            *any_acked = true;
            out.exc_other = v;
        }
    }
    if (disp & RM_INTR_DISPATCH_CTRL_DISP) != 0 {
        let ctrl = read32_checked(io, NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP)?;
        let w1c = ctrl & CTRL_DISP_EVT_W1C_MASK;
        if w1c != 0 {
            io.write32(NV_PDISP_FE_EVT_STAT_CTRL_DISP, w1c)?;
            *any_acked = true;
            out.ctrl_disp = ctrl;
            out.sv_mask = (ctrl & CTRL_DISP_SV_MASK) as u8;
        } else {
            out.ctrl_disp = ctrl;
        }
        if (ctrl & CTRL_DISP_ERROR) != 0 {
            let err_disp = read32_checked(io, NV_PDISP_FE_EVT_STAT_ERROR_DISP)?;
            if err_disp != 0 {
                io.write32(NV_PDISP_FE_EVT_STAT_ERROR_DISP, err_disp)?;
                *any_acked = true;
                out.error_disp = err_disp;
            }
            let err_fp16 = read32_checked(io, NV_PDISP_FE_EVT_STAT_ERROR_FP16)?;
            if err_fp16 != 0 {
                io.write32(NV_PDISP_FE_EVT_STAT_ERROR_FP16, err_fp16)?;
                *any_acked = true;
                out.error_fp16 = err_fp16;
            }
            for (h, slot) in out.head_errors.iter_mut().enumerate().take(heads) {
                let reg = NV_PDISP_HEAD_ERR_STAT_BASE + (h as u32) * NV_PDISP_HEAD_STRIDE;
                let he = read32_checked(io, reg)?;
                if he != 0 {
                    io.write32(reg, he)?;
                    *any_acked = true;
                    *slot = he;
                }
            }
            let err_addr = io.read32(NV_PDISP_FE_ERR_ADDR)?;
            // Confirm GPU liveness when FE_ERR_ADDR reads all ones, using RM_INTR_DISPATCH
            // whose reserved upper bits [31:14] never read all ones on live hardware.
            if err_addr == u32::MAX && is_pri_fault_word(io.read32(NV_PDISP_FE_RM_INTR_DISPATCH)?) {
                return Err(NV_ERR_GPU_IS_LOST);
            }
            out.fe_err_addr = err_addr;
        }
        if (ctrl & CTRL_DISP_AWAKEN) != 0 {
            let aw = read32_checked(io, NV_PDISP_FE_EVT_STAT_AWAKEN_WIN)?;
            if aw != 0 {
                io.write32(NV_PDISP_FE_EVT_STAT_AWAKEN_WIN, aw)?;
                *any_acked = true;
                out.awaken_win = aw;
            }
            let ao = read32_checked(io, NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER)?;
            if ao != 0 {
                io.write32(NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER, ao)?;
                *any_acked = true;
                out.awaken_other = ao;
            }
        }
    }
    if (disp & RM_INTR_DISPATCH_OR) != 0 {
        let or_st = read32_checked(io, NV_PDISP_FE_RM_INTR_STAT_OR)?;
        if or_st != 0 {
            io.write32(NV_PDISP_FE_EVT_STAT_OR, or_st)?;
            *any_acked = true;
            out.or_mask = or_st;
        }
    }

    Ok(())
}

/// Top-half PDISP interrupt reader and W1C acknowledger matching `[BIN-580]` `_nv024679rm`,
/// `_nv041492rm`, and `_nv023627rm`. Strictly `v03_00`-safe (never touches GA102+ `0x611868`).
///
/// If a register error occurs *after* at least one hardware event has already been W1C-cleared,
/// returns `Ok(status)` with `status.partial_error = Some(err)` so already-acknowledged
/// supervisor stages, vblanks, and exceptions are never silently discarded.
pub fn read_and_ack_pdisp_intr(
    io: &mut impl RegisterIo,
    num_heads: u8,
) -> Result<PdispIntrStatus, NvStatus> {
    let disp = read32_checked(io, NV_PDISP_FE_RM_INTR_DISPATCH)?;
    let mut out = PdispIntrStatus {
        dispatch_raw: disp,
        ..PdispIntrStatus::default()
    };
    let heads = (num_heads as usize).min(GV100_MAX_HEADS);
    let mut any_acked = false;

    if let Err(e) = collect_pdisp_intr_events(io, disp, heads, &mut out, &mut any_acked) {
        if any_acked {
            out.any_acked = true;
            out.partial_error = Some(e);
            return Ok(out);
        }
        return Err(e);
    }

    out.any_acked = any_acked;
    Ok(out)
}

/// Enables PMGR RM AUX HPD/IRQ interrupts in `0xDC68` (`4*p + {0:PLUG, 1:UNPLUG, 2:IRQ}`)
/// and arms `NV_PMC_INTR_EN_SET(0)` bit 21 (`NV_PMC_INTR_PMGR`).
pub fn enable_pmgr_aux_intr(io: &mut impl RegisterIo, port_mask: u8) -> Result<(), NvStatus> {
    let mut en_bits = 0u32;
    for p in 0..4u32 {
        if ((port_mask >> p) & 1) != 0 {
            // PLUG (0) | UNPLUG (1) | IRQ (2)
            en_bits |= 0x7 << (p * 4);
        }
    }
    let cur = read32_checked(io, NV_PMGR_RM_INTR_EN_AUX)?;
    io.write32(NV_PMGR_RM_INTR_EN_AUX, cur | en_bits)?;
    io.write32(NV_PMC_INTR_EN_SET_0, NV_PMC_INTR_PMGR)
}

/// Reads and W1C acknowledges `NV_PMGR_RM_INTR_AUX` (`0xDC60`, `_nv026403rm`).
pub fn read_and_ack_pmgr_aux_intr(io: &mut impl RegisterIo) -> Result<PmgrAuxIntrStatus, NvStatus> {
    let raw = read32_checked(io, NV_PMGR_RM_INTR_AUX)?;
    if raw != 0 {
        io.write32(NV_PMGR_RM_INTR_AUX, raw)?;
    }
    let mut st = PmgrAuxIntrStatus {
        raw,
        ..PmgrAuxIntrStatus::default()
    };
    for p in 0..4u32 {
        let nib = (raw >> (p * 4)) & 0xf;
        if (nib & 0x1) != 0 {
            st.plug_mask |= 1u8 << p;
        }
        if (nib & 0x2) != 0 {
            st.unplug_mask |= 1u8 << p;
        }
        if (nib & 0x4) != 0 {
            st.irq_mask |= 1u8 << p;
        }
        if (nib & 0x8) != 0 {
            st.aux_done_mask |= 1u8 << p;
        }
    }
    Ok(st)
}

// ============================================================================
// 11. VPLL (`0x614128..54`) & CMGR (`0x612200`/`0x612300`/`0x612304`/`0x612308`)
// ============================================================================

/// Solved GV100 VPLL divider and optional fractional SDM parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VpllCoeffs {
    pub mdiv: u8,
    pub ndiv: u8,
    pub pldiv: u8,
    pub en_sdm: bool,
    pub sdm_din: i16,
}

impl VpllCoeffs {
    /// Packs `VPLL_COEFF` (`0x614144 + h*0x800`: `[7:0] MDIV`, `[15:8] NDIV`, `[21:16] PLDIV`).
    #[inline]
    pub const fn encode_coeff_reg(self) -> u32 {
        (self.mdiv as u32) | ((self.ndiv as u32) << 8) | (((self.pldiv as u32) & 0x3f) << 16)
    }

    /// Computes actual output pixel clock frequency in kHz for `ref_khz` (integer math only).
    pub const fn actual_khz(self, ref_khz: u32) -> u32 {
        let denom = (self.mdiv as u64) * (self.pldiv as u64);
        if denom == 0 {
            return 0;
        }
        if !self.en_sdm {
            (((ref_khz as u64) * (self.ndiv as u64) + denom / 2) / denom) as u32
        } else {
            let num_8192 = (self.ndiv as i64) * 8192 + 4096 + (self.sdm_din as i64);
            if num_8192 <= 0 {
                return 0;
            }
            let d = denom * 8192;
            (((ref_khz as u64) * (num_8192 as u64) + d / 2) / d) as u32
        }
    }
}

/// Solves exact GV100 VPLL `(mdiv, ndiv, pldiv, en_sdm, sdm_din)` coefficients for
/// `target_pclk_khz` from `ref_khz` (typically `27_000` kHz XTAL).
///
/// Prefers exact integer (`en_sdm = false`) solutions first; falls back to 13-bit signed
/// SDM fractional synthesis (`ndiv + 0.5 + sdm_din / 8192`) for arbitrary pixel clocks.
pub fn solve_vpll_v0300(target_pclk_khz: u32, ref_khz: u32) -> Result<VpllCoeffs, NvStatus> {
    if target_pclk_khz == 0 || ref_khz == 0 || target_pclk_khz > 1_620_000 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let target = u64::from(target_pclk_khz);
    let f_ref = u64::from(ref_khz);

    let mut best: Option<(u64, bool, VpllCoeffs)> = None;

    for mdiv in 1u8..=2 {
        let pfd = f_ref / u64::from(mdiv);
        if pfd < 10_000 {
            continue;
        }
        for pldiv in 1u8..=63 {
            let vco = target.saturating_mul(u64::from(pldiv));
            if !(VPLL_VCO_MIN_KHZ..=VPLL_VCO_MAX_KHZ).contains(&vco) {
                continue;
            }
            // 1) Integer candidate — validate exact synthesized VCO (f_ref * n_int / mdiv)
            //    against [VPLL_VCO_MIN_KHZ, VPLL_VCO_MAX_KHZ] after rounding before ranking.
            let n_int = (vco.saturating_mul(u64::from(mdiv)) + f_ref / 2) / f_ref;
            if (20..=255).contains(&n_int) {
                let vco_num = u128::from(f_ref) * u128::from(n_int);
                let min_num = u128::from(VPLL_VCO_MIN_KHZ) * u128::from(mdiv);
                let max_num = u128::from(VPLL_VCO_MAX_KHZ) * u128::from(mdiv);
                if vco_num >= min_num && vco_num <= max_num {
                    let c_int = VpllCoeffs {
                        mdiv,
                        ndiv: n_int as u8,
                        pldiv,
                        en_sdm: false,
                        sdm_din: 0,
                    };
                    let act = u64::from(c_int.actual_khz(ref_khz));
                    let err = act.abs_diff(target);
                    let replace = match best {
                        None => true,
                        Some((b_err, b_sdm, _)) => err < b_err || (err == b_err && b_sdm),
                    };
                    if replace {
                        best = Some((err, false, c_int));
                        if err == 0 {
                            return Ok(c_int);
                        }
                    }
                }
            }

            // 2) Fractional SDM candidate: vco = f_ref * (ndiv + 0.5 + sdm_din / 8192) / mdiv
            //    => 8192 * ndiv + 4096 + sdm_din = round(vco * mdiv * 8192 / f_ref)
            let scaled =
                (vco.saturating_mul(u64::from(mdiv)).saturating_mul(8192) + f_ref / 2) / f_ref;
            let n_floor = scaled / 8192;
            let rem = (scaled % 8192) as i64; // 0..8191
            let sdm_din = (rem - 4096).clamp(-4096, 4095) as i16;
            if (20..=255).contains(&n_floor) {
                let num_8192 = (n_floor as i64) * 8192 + 4096 + i64::from(sdm_din);
                if num_8192 > 0 {
                    let vco_num = u128::from(f_ref) * (num_8192 as u128);
                    let scale = u128::from(mdiv) * 8192u128;
                    let min_num = u128::from(VPLL_VCO_MIN_KHZ) * scale;
                    let max_num = u128::from(VPLL_VCO_MAX_KHZ) * scale;
                    if vco_num >= min_num && vco_num <= max_num {
                        let c_sdm = VpllCoeffs {
                            mdiv,
                            ndiv: n_floor as u8,
                            pldiv,
                            en_sdm: true,
                            sdm_din,
                        };
                        let act = u64::from(c_sdm.actual_khz(ref_khz));
                        let err = act.abs_diff(target);
                        let replace = match best {
                            None => true,
                            Some((b_err, _, _)) => err < b_err,
                        };
                        if replace {
                            best = Some((err, true, c_sdm));
                        }
                    }
                }
            }
        }
    }

    best.map(|(_, _, c)| c).ok_or(NvStatus::INVALID_ARGUMENT)
}

/// Raster Generator (RG) clock operating mode (`FE_CMGR_CLK_RG`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgClkMode {
    Normal,
    Safe,
}

/// Switches `FE_CMGR_CLK_RG(head)` (`0x612200 + h*0x800`) between `SAFE` (`0x80`) and
/// `NORMAL` (`0x40`) with optional divider (`div = 0..=15` -> `/1..=/16`).
pub fn set_rg_clk_mode(
    io: &mut impl RegisterIo,
    head: u8,
    mode: RgClkMode,
    div: u8,
) -> Result<(), NvStatus> {
    if head >= ARCH_MAX_HEADS || div > 15 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = NV_PDISP_FE_CMGR_CLK_RG_BASE + u32::from(head) * NV_PDISP_HEAD_STRIDE;
    let cur = read32_checked(io, reg)?;
    let mode_bits = match mode {
        RgClkMode::Normal => CMGR_CLK_RG_MODE_NORMAL,
        RgClkMode::Safe => CMGR_CLK_RG_MODE_SAFE,
    };
    let next =
        (cur & !(CMGR_CLK_RG_MODE_MASK | CMGR_CLK_RG_DIV_MASK)) | mode_bits | u32::from(div & 0xf);
    io.write32(reg, next)
}

/// Programs GV100 `VPLL(head)` (`0x614128..0x614154 + h*0x800`) with full `[BIN-580]`
/// `RG SAFE -> clear VPLL_CFG2[11] across ALL heads (_nv020859rm) -> program + lock -> RG NORMAL`.
pub fn program_vpll_v0300(
    io: &mut impl RegisterIo,
    head: u8,
    num_heads: u8,
    coeffs: VpllCoeffs,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    if head >= GV100_MAX_HEADS as u8 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let heads = num_heads.clamp(1, GV100_MAX_HEADS as u8);
    let h_off = u32::from(head) * NV_PDISP_HEAD_STRIDE;

    // 1. Switch RG clock to SAFE before touching VPLL.
    set_rg_clk_mode(io, head, RgClkMode::Safe, 0)?;

    // 2. [HIDDEN-580] `_nv020859rm+0xc8..0x108` ERRATA: clear VPLL_CFG2[11] (0x800) across ALL heads!
    for h in 0..heads {
        let cfg2_reg = NV_PDISP_VPLL_CFG2_BASE + u32::from(h) * NV_PDISP_HEAD_STRIDE;
        let v = read32_checked(io, cfg2_reg)?;
        io.write32(cfg2_reg, v & !VPLL_CFG2_ERRATA_BIT11)?;
    }

    // 3. Select XTAL (27 MHz) reference in VCLK_REF_SWITCH(head).
    let ref_reg = NV_PDISP_VCLK_REF_SWITCH_BASE + h_off;
    let ref_val = read32_checked(io, ref_reg)?;
    io.write32(
        ref_reg,
        (ref_val & !VCLK_REF_SWITCH_SRC_MASK) | VCLK_REF_SWITCH_SRC_XTAL,
    )?;

    // 4. Disable VPLL, write COEFF + SSD0/SSD1 + CFG2, then enable and poll PLL_LOCK (bit 17).
    let cfg_reg = NV_PDISP_VPLL_CFG_BASE + h_off;
    let cfg_cur = read32_checked(io, cfg_reg)?;
    io.write32(cfg_reg, cfg_cur & !VPLL_CFG_ENABLE)?;

    io.write32(NV_PDISP_VPLL_COEFF_BASE + h_off, coeffs.encode_coeff_reg())?;
    let ssd0 = if coeffs.en_sdm {
        u32::from(coeffs.sdm_din as u16) << 16
    } else {
        0
    };
    io.write32(NV_PDISP_VPLL_SSD0_BASE + h_off, ssd0)?;
    io.write32(NV_PDISP_VPLL_SSD1_BASE + h_off, 0)?;

    let cfg2_reg = NV_PDISP_VPLL_CFG2_BASE + h_off;
    let mut cfg2 = read32_checked(io, cfg2_reg)?
        & !(VPLL_CFG2_EN_SDM | VPLL_CFG2_EN_SSC | VPLL_CFG2_ERRATA_BIT11);
    if coeffs.en_sdm {
        cfg2 |= VPLL_CFG2_EN_SDM;
    }
    io.write32(cfg2_reg, cfg2)?;

    io.write32(cfg_reg, (cfg_cur & !VPLL_CFG_SYNC_MODE) | VPLL_CFG_ENABLE)?;
    poll_mask_eq(io, cfg_reg, VPLL_CFG_PLL_LOCK, VPLL_CFG_PLL_LOCK, delay_us)?;

    // 5. Route VPLL to VCLK_OUT (`_nv021041rm+0xe5`: bit 0 ENABLE | bit 8 VPLL_SEL).
    let out_reg = NV_PDISP_VCLK_OUT_BASE + h_off;
    let out_cur = read32_checked(io, out_reg)?;
    io.write32(out_reg, out_cur | VCLK_OUT_ENABLE | VCLK_OUT_VPLL_SEL)?;

    // 6. Switch RG clock back to NORMAL.
    set_rg_clk_mode(io, head, RgClkMode::Normal, 0)
}

/// DisplayPort / TMDS link speed codes for `FE_CMGR_CLK_SOR[22:18]` and DPCD `0x00100`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DpLinkRate {
    /// 1.62 Gbps/lane (`0x06`).
    Rbr = 0x06,
    /// 2.70 Gbps/lane (`0x0A`; also standard TMDS).
    Hbr = 0x0a,
    /// 5.40 Gbps/lane (`0x14`; also TMDS high-speed > 340 MHz).
    Hbr2 = 0x14,
    /// 8.10 Gbps/lane (`0x1E`, DP 1.4).
    Hbr3 = 0x1e,
}

impl DpLinkRate {
    #[inline]
    pub const fn from_dpcd_bw(code: u8) -> Option<Self> {
        match code {
            0x06 => Some(Self::Rbr),
            0x0a => Some(Self::Hbr),
            0x14 => Some(Self::Hbr2),
            0x1e => Some(Self::Hbr3),
            _ => None,
        }
    }

    #[inline]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Link symbol clock in kHz (`code * 27_000`).
    #[inline]
    pub const fn symbol_clk_khz(self) -> u32 {
        (self as u32) * 27_000
    }
}

/// Configuration for `FE_CMGR_CLK_SOR(s)` (`0x612300`) and `FE_CMGR_CLK_SOR_CTRL(s)` (`0x612304`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SorClkConfig {
    pub head: Option<u8>,
    pub pad_link: Option<u8>,
    pub link_speed: u8,
    pub mode_bypass: u8,
    pub clk_source: u8,
    pub div: u8,
    pub pll_ref_div: u8,
    pub safe_mode: bool,
}

/// Programs the SOR-to-physical-pad crossbar `FE_CMGR_CLK_LINK_CTRL(link)` (`0x612308 + l*0x80`).
pub fn configure_link_crossbar(
    io: &mut impl RegisterIo,
    link: u8,
    sor: Option<u8>,
    secondary: bool,
) -> Result<(), NvStatus> {
    if usize::from(link) >= GV100_MAX_PAD_LINKS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let frontend = match sor {
        None => 0u32,
        Some(s) if s < ARCH_MAX_SORS => 1 + u32::from(s),
        Some(_) => return Err(NvStatus::INVALID_ARGUMENT),
    };
    let reg =
        NV_PDISP_FE_CMGR_CLK_LINK_CTRL_BASE + u32::from(link) * NV_PDISP_FE_CMGR_CLK_LINK_STRIDE;
    let cur = read32_checked(io, reg)?;
    let next = (cur & !(CMGR_CLK_LINK_CTRL_FRONTEND_MASK | CMGR_CLK_LINK_CTRL_SECONDARY))
        | frontend
        | if secondary {
            CMGR_CLK_LINK_CTRL_SECONDARY
        } else {
            0
        };
    io.write32(reg, next)
}

/// Programs `FE_CMGR_CLK_SOR(s)` (`0x612300 + s*0x800`) and `[HIDDEN-580]`
/// `FE_CMGR_CLK_SOR_CTRL(s)` (`0x612304 + s*0x800 = 0x04 | (link << 3)` when enabled, `0` disabled;
/// `_nv022898rm`).
pub fn configure_sor_clock(
    io: &mut impl RegisterIo,
    sor: u8,
    cfg: &SorClkConfig,
) -> Result<(), NvStatus> {
    if sor >= ARCH_MAX_SORS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let head_bits = match cfg.head {
        None => 0xfu32,
        Some(h) if h < ARCH_MAX_HEADS => u32::from(h),
        Some(_) => return Err(NvStatus::INVALID_ARGUMENT),
    };
    let mode_bits = if cfg.safe_mode {
        CMGR_CLK_RG_MODE_SAFE
    } else {
        CMGR_CLK_RG_MODE_NORMAL
    };
    let clk_val = u32::from(cfg.div & 0xf)
        | mode_bits
        | (u32::from(cfg.pll_ref_div & 0xf) << 8)
        | (head_bits << 12)
        | (u32::from(cfg.mode_bypass & 0x3) << 16)
        | (u32::from(cfg.link_speed & 0x1f) << 18)
        | (u32::from(cfg.clk_source & 0x3) << 24);
    let ctrl_val = match cfg.pad_link {
        None => 0u32,
        Some(l) if usize::from(l) < GV100_MAX_PAD_LINKS => {
            CMGR_CLK_SOR_CTRL_FDBK_OVR_EN | (u32::from(l) << CMGR_CLK_SOR_CTRL_LINK_SHIFT)
        }
        Some(_) => return Err(NvStatus::INVALID_ARGUMENT),
    };
    let s_off = u32::from(sor) * NV_PDISP_SOR_STRIDE;
    io.write32(NV_PDISP_FE_CMGR_CLK_SOR_BASE + s_off, clk_val)?;
    io.write32(NV_PDISP_FE_CMGR_CLK_SOR_CTRL_BASE + s_off, ctrl_val)
}

// ============================================================================
// 12. IHUB / IMP Mempool & Hidden Watermarks (`_nv038811rm`, `_nv039033rm`, `_nv039043rm`)
// ============================================================================

/// Complete GV100 IHUB mempool, fetch meter, request limit, and critical watermark plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IhubPlanV0300 {
    pub num_windows: u8,
    pub num_heads: u8,
    pub win_entries: [u16; GV100_MAX_WINDOWS],
    pub win_fetch_slots: [u8; GV100_MAX_WINDOWS],
    pub win_req_limit: [u16; GV100_MAX_WINDOWS],
    pub curs_entries: [u16; GV100_MAX_HEADS],
    pub curs_fetch_slots: [u8; GV100_MAX_HEADS],
    pub curs_req_limit: [u16; GV100_MAX_HEADS],
}

/// Computes a balanced anti-underflow IHUB mempool plan matching `_nv038811rm`:
/// reserves `16` (`0x10`) entries per active cursor and distributes remaining entries
/// across active windows (`sum(win) + sum(curs) <= total_entries`).
pub fn compute_ihub_plan_v0300(
    total_entries: u16,
    active_win_mask: u8,
    active_curs_mask: u8,
    num_windows: u8,
    num_heads: u8,
) -> Result<IhubPlanV0300, NvStatus> {
    let nw = usize::from(num_windows).min(GV100_MAX_WINDOWS);
    let nh = usize::from(num_heads).min(GV100_MAX_HEADS);
    let mut plan = IhubPlanV0300 {
        num_windows: nw as u8,
        num_heads: nh as u8,
        win_entries: [0; GV100_MAX_WINDOWS],
        win_fetch_slots: [0; GV100_MAX_WINDOWS],
        win_req_limit: [0; GV100_MAX_WINDOWS],
        curs_entries: [0; GV100_MAX_HEADS],
        curs_fetch_slots: [0; GV100_MAX_HEADS],
        curs_req_limit: [0; GV100_MAX_HEADS],
    };

    let mut used = 0u32;
    for h in 0..nh {
        if ((active_curs_mask >> h) & 1) != 0 {
            plan.curs_entries[h] = IHUB_CURSOR_DEFAULT_ENTRIES;
            plan.curs_fetch_slots[h] = IHUB_CURS_DEFAULT_FETCH_SLOTS;
            plan.curs_req_limit[h] = IHUB_DEFAULT_REQ_LIMIT;
            used += u32::from(IHUB_CURSOR_DEFAULT_ENTRIES);
        }
    }
    if used > u32::from(total_entries) {
        return Err(NvStatus::INSUFFICIENT_RESOURCES);
    }

    let active_wins = (active_win_mask & ((1u16 << nw) - 1) as u8).count_ones();
    let avail = u32::from(total_entries) - used;
    if let Some(per_win_u32) = avail.checked_div(active_wins) {
        let per_win = per_win_u32 as u16;
        if per_win == 0 {
            return Err(NvStatus::INSUFFICIENT_RESOURCES);
        }
        for w in 0..nw {
            if ((active_win_mask >> w) & 1) != 0 {
                plan.win_entries[w] = per_win;
                plan.win_fetch_slots[w] = IHUB_WIN_DEFAULT_FETCH_SLOTS;
                plan.win_req_limit[w] = IHUB_DEFAULT_REQ_LIMIT;
            }
        }
    }

    Ok(plan)
}

/// Programs IHUB window/cursor pools, fetch meters, request limits, `[HIDDEN-580]`
/// critical watermarks (`0x628030/34`, `0x62C030/34`), and latches via `0x62E018 = 0x8000_0000`.
pub fn program_ihub_v0300(
    io: &mut impl RegisterIo,
    plan: &IhubPlanV0300,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    // Enable REQ_LIMIT (`bit 30`, `_nv038808rm`) in IHUB_COMMON_MISC_CTL.
    let misc = read32_checked(io, NV_PDISP_IHUB_COMMON_MISC_CTL)?;
    io.write32(
        NV_PDISP_IHUB_COMMON_MISC_CTL,
        misc | IHUB_MISC_CTL_REQ_LIMIT,
    )?;

    let nw = usize::from(plan.num_windows).min(GV100_MAX_WINDOWS);
    for w in 0..nw {
        let off = (w as u32) * NV_PDISP_IHUB_STRIDE;
        let entries = plan.win_entries[w];
        io.write32(
            NV_PDISP_IHUB_WINDOW_POOL_CONFIG_BASE + off,
            u32::from(entries),
        )?;
        if entries > 0 {
            io.write32(
                NV_PDISP_IHUB_WINDOW_FETCH_METER_BASE + off,
                u32::from(plan.win_fetch_slots[w]),
            )?;
            io.write32(
                NV_PDISP_IHUB_WINDOW_REQ_LIMIT_BASE + off,
                u32::from(plan.win_req_limit[w] & 0xfff),
            )?;
            io.write32(
                NV_PDISP_IHUB_WINDOW_CRIT_WM_CTL_BASE + off,
                IHUB_WATERMARK_CTL_ACTIVE,
            )?;
            io.write32(
                NV_PDISP_IHUB_WINDOW_CRIT_WM_BASE + off,
                ihub_critical_watermark_v0300(entries),
            )?;
        } else {
            io.write32(NV_PDISP_IHUB_WINDOW_CRIT_WM_CTL_BASE + off, 0)?;
            io.write32(
                NV_PDISP_IHUB_WINDOW_CRIT_WM_BASE + off,
                IHUB_WATERMARK_DISABLED,
            )?;
        }
    }

    let nh = usize::from(plan.num_heads).min(GV100_MAX_HEADS);
    for h in 0..nh {
        let off = (h as u32) * NV_PDISP_IHUB_STRIDE;
        let entries = plan.curs_entries[h];
        io.write32(
            NV_PDISP_IHUB_CURS_POOL_CONFIG_BASE + off,
            u32::from(entries),
        )?;
        if entries > 0 {
            io.write32(
                NV_PDISP_IHUB_CURS_FETCH_METER_BASE + off,
                u32::from(plan.curs_fetch_slots[h]),
            )?;
            io.write32(
                NV_PDISP_IHUB_CURS_REQ_LIMIT_BASE + off,
                u32::from(plan.curs_req_limit[h] & 0xfff),
            )?;
            io.write32(
                NV_PDISP_IHUB_CURS_CRIT_WM_CTL_BASE + off,
                IHUB_WATERMARK_CTL_ACTIVE,
            )?;
            io.write32(
                NV_PDISP_IHUB_CURS_CRIT_WM_BASE + off,
                ihub_critical_watermark_v0300(entries),
            )?;
        } else {
            io.write32(NV_PDISP_IHUB_CURS_CRIT_WM_CTL_BASE + off, 0)?;
            io.write32(
                NV_PDISP_IHUB_CURS_CRIT_WM_BASE + off,
                IHUB_WATERMARK_DISABLED,
            )?;
        }
    }

    // Latch IHUB config and wait for hardware UPDATE bit 31 and pool STATUS bits to clear.
    io.write32(
        NV_PDISP_IHUB_COMMON_CONFIG_CONTROL,
        IHUB_CONFIG_CONTROL_UPDATE,
    )?;
    poll_mask_eq(
        io,
        NV_PDISP_IHUB_COMMON_CONFIG_CONTROL,
        IHUB_CONFIG_CONTROL_UPDATE,
        0,
        delay_us,
    )?;
    for (w, &entries) in plan.win_entries.iter().enumerate().take(nw) {
        if entries > 0 {
            poll_mask_eq(
                io,
                NV_PDISP_IHUB_WINDOW_POOL_CONFIG_BASE + (w as u32) * NV_PDISP_IHUB_STRIDE,
                IHUB_POOL_STATUS_PENDING,
                0,
                delay_us,
            )?;
        }
    }
    for (h, &entries) in plan.curs_entries.iter().enumerate().take(nh) {
        if entries > 0 {
            poll_mask_eq(
                io,
                NV_PDISP_IHUB_CURS_POOL_CONFIG_BASE + (h as u32) * NV_PDISP_IHUB_STRIDE,
                IHUB_POOL_STATUS_PENDING,
                0,
                delay_us,
            )?;
        }
    }
    Ok(())
}

// ============================================================================
// 13. SOR / SF DP 1.4 & HDMI 2.0 + Lane 0<->2 Swap + Link Training
// ============================================================================

/// Exact `[BIN-580]` `_nv056981rm` byte-to-DP-lane packer for `DRIVE_CURRENT`,
/// `PREEMPHASIS`, and `PRESHOOT`.
///
/// - Normal (`is_lane_swapped == false`): `[l0, l1, l2, l3]` -> bits `[7:0], [15:8], [23:16], [31:24]`.
/// - Swapped (`is_lane_swapped == true`): **DP lane 0 <-> lane 2 swap** (`l2` in `[7:0]`, `l0` in `[23:16]`),
///   while lanes 1 & 3 stay fixed!
#[inline]
pub const fn pack_dp_lane_bytes(lanes: [u8; 4], is_lane_swapped: bool) -> u32 {
    if is_lane_swapped {
        (lanes[2] as u32)
            | ((lanes[1] as u32) << 8)
            | ((lanes[0] as u32) << 16)
            | ((lanes[3] as u32) << 24)
    } else {
        (lanes[0] as u32)
            | ((lanes[1] as u32) << 8)
            | ((lanes[2] as u32) << 16)
            | ((lanes[3] as u32) << 24)
    }
}

/// Inverse of [`pack_dp_lane_bytes`] (`[BIN-580]` `_nv056981rm`).
#[inline]
pub const fn unpack_dp_lane_bytes(word: u32, is_lane_swapped: bool) -> [u8; 4] {
    let b0 = (word & 0xff) as u8;
    let b1 = ((word >> 8) & 0xff) as u8;
    let b2 = ((word >> 16) & 0xff) as u8;
    let b3 = ((word >> 24) & 0xff) as u8;
    if is_lane_swapped {
        [b2, b1, b0, b3]
    } else {
        [b0, b1, b2, b3]
    }
}

/// Executes the exact `[HIDDEN-580]` `_nv057062rm` SOR power-on sequencer sequence:
/// `INST0=0x8000`, `INST8=0x28000`, `SEQ_CTL=(v & 0xBFFF000F) | 0x8800`,
/// `SOR_PWR=(v & 0xFFFEFFFF) | 0x80000001`, then polls `SOR_PWR[31] == 0`.
pub fn sor_power_on_v0300(
    io: &mut impl RegisterIo,
    sor: u8,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    if sor >= ARCH_MAX_SORS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let s_off = u32::from(sor) * NV_PDISP_SOR_STRIDE;
    io.write32(NV_PDISP_SOR_SEQ_INST0_BASE + s_off, SOR_SEQ_INST0_VAL)?;
    io.write32(NV_PDISP_SOR_SEQ_INST8_BASE + s_off, SOR_SEQ_INST8_VAL)?;

    let seq_ctl = read32_checked(io, NV_PDISP_SOR_SEQ_CTL_BASE + s_off)?;
    io.write32(
        NV_PDISP_SOR_SEQ_CTL_BASE + s_off,
        (seq_ctl & SOR_SEQ_CTL_MASK) | SOR_SEQ_CTL_PD_PC_8,
    )?;

    let pwr_reg = NV_PDISP_SOR_PWR_BASE + s_off;
    let pwr = read32_checked(io, pwr_reg)?;
    io.write32(pwr_reg, (pwr & 0xfffe_ffff) | 0x8000_0001)?;
    poll_mask_eq(io, pwr_reg, SOR_PWR_SETTING_NEW, 0, delay_us)?;
    Ok(())
}

/// Initializes `SOR_PLL0` (`0x61C00C`: `(v & 0xF0F0F0FF) | 0x05050300`, `_nv056935rm`)
/// and waits for PLL lock (`SOR_PLL4[13]` bypass check, else poll `SOR_DP_PLL_STATUS[0] == 1`,
/// `_nv057084rm`).
pub fn sor_init_pll_and_wait_lock_v0300(
    io: &mut impl RegisterIo,
    sor: u8,
    sublink: u8,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    if sor >= ARCH_MAX_SORS || sublink >= 2 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let s_off = u32::from(sor) * NV_PDISP_SOR_STRIDE;
    let j_off = u32::from(sublink) * NV_PDISP_SOR_SUBLINK_STRIDE;

    let pll0_reg = NV_PDISP_SOR_PLL0_BASE + s_off;
    let pll0 = read32_checked(io, pll0_reg)?;
    io.write32(pll0_reg, (pll0 & SOR_PLL0_MASK) | SOR_PLL0_DEFAULT_BITS)?;

    let pll4 = read32_checked(io, NV_PDISP_SOR_PLL4_BASE + s_off)?;
    if (pll4 & SOR_PLL4_LOCK_BYPASS) == 0 {
        poll_mask_eq(
            io,
            NV_PDISP_SOR_DP_PLL_STATUS_BASE + s_off + j_off,
            SOR_DP_PLL_STATUS_LOCK,
            SOR_DP_PLL_STATUS_LOCK,
            delay_us,
        )?;
    }
    Ok(())
}

/// Triggers the SOR lane power sequencer (`0x61C034`, `_nv056917rm`) up or down.
pub fn sor_lane_sequencer_v0300(
    io: &mut impl RegisterIo,
    sor: u8,
    power_up: bool,
    delay_val: u8,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    if sor >= ARCH_MAX_SORS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = NV_PDISP_SOR_LANE_SEQ_CTL_BASE + u32::from(sor) * NV_PDISP_SOR_STRIDE;
    poll_mask_eq(io, reg, SOR_LANE_SEQ_CTL_SETTING_NEW, 0, delay_us)?;
    let cmd = ((u32::from(delay_val) & 0xf) << 12)
        | if power_up { 0 } else { (1 << 16) | (1 << 20) }
        | SOR_LANE_SEQ_CTL_SETTING_NEW;
    io.write32(reg, cmd)?;
    poll_mask_eq(io, reg, SOR_LANE_SEQ_CTL_SETTING_NEW, 0, delay_us)?;
    Ok(())
}

/// DisplayPort test pattern generator modes for `SOR_DP_TPG` (`0x61C110`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DpTrainingPattern {
    None = 0x0,
    Tps1 = 0x1,
    Tps2 = 0x2,
    Tps3 = 0x3,
    Tps4 = 0x0b,
}

impl DpTrainingPattern {
    #[inline]
    pub const fn dpcd_training_pattern_byte(self) -> u8 {
        match self {
            Self::None => 0x00,
            Self::Tps1 => 0x21, // SCRAMBLING_DISABLE | TPS1
            Self::Tps2 => 0x22, // SCRAMBLING_DISABLE | TPS2
            Self::Tps3 => 0x23, // SCRAMBLING_DISABLE | TPS3
            Self::Tps4 => 0x07, // DP 1.4 TPS4 (scrambler enabled)
        }
    }
}

/// Programs `SOR_DP_TPG(sor, sublink)` (`0x61C110`) for `lane_count` active lanes.
pub fn sor_set_dp_tpg(
    io: &mut impl RegisterIo,
    sor: u8,
    sublink: u8,
    pattern: DpTrainingPattern,
    lane_count: u8,
) -> Result<(), NvStatus> {
    if sor >= ARCH_MAX_SORS || sublink >= 2 || dp_lane_mask(lane_count) == 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let lane_byte: u32 = match pattern {
        DpTrainingPattern::None => (1 << 4) | (1 << 6), // scrambler + 8b10b
        DpTrainingPattern::Tps1 | DpTrainingPattern::Tps2 | DpTrainingPattern::Tps3 => {
            (pattern as u32) | (1 << 6) // pattern + 8b10b, scrambler off
        }
        DpTrainingPattern::Tps4 => (pattern as u32) | (1 << 4) | (1 << 6),
    };
    let mut val = 0u32;
    for lane in 0..u32::from(lane_count) {
        val |= lane_byte << (lane * 8);
    }
    let reg = NV_PDISP_SOR_DP_TPG_BASE
        + u32::from(sor) * NV_PDISP_SOR_STRIDE
        + u32::from(sublink) * NV_PDISP_SOR_SUBLINK_STRIDE;
    io.write32(reg, val)
}

/// Writes per-lane drive current (`0x61C118`), pre-emphasis (`0x61C120`), and preshoot
/// (`0x61C14C`) with exact `[BIN-580]` `_nv056981rm` lane 0<->2 swap handling.
pub fn sor_write_dp_lane_electrical(
    io: &mut impl RegisterIo,
    sor: u8,
    sublink: u8,
    is_lane_swapped: bool,
    drive_current: [u8; 4],
    preemphasis: [u8; 4],
    preshoot: [u8; 4],
) -> Result<(), NvStatus> {
    if sor >= ARCH_MAX_SORS || sublink >= 2 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let off =
        u32::from(sor) * NV_PDISP_SOR_STRIDE + u32::from(sublink) * NV_PDISP_SOR_SUBLINK_STRIDE;
    io.write32(
        NV_PDISP_SOR_LANE_DRIVE_CURRENT_BASE + off,
        pack_dp_lane_bytes(drive_current, is_lane_swapped),
    )?;
    io.write32(
        NV_PDISP_SOR_LANE_PREEMPHASIS_BASE + off,
        pack_dp_lane_bytes(preemphasis, is_lane_swapped),
    )?;
    io.write32(
        NV_PDISP_SOR_PRESHOOT_BASE + off,
        pack_dp_lane_bytes(preshoot, is_lane_swapped),
    )
}

/// Tears down a DP SOR/SF link per `[BIN-580]` `_nv025750rm` & `_nv025988rm`.
pub fn sor_dp_teardown_v0300(
    io: &mut impl RegisterIo,
    sor: u8,
    sublink: u8,
    head: Option<u8>,
) -> Result<(), NvStatus> {
    if sor >= ARCH_MAX_SORS || sublink >= 2 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    if let Some(h) = head {
        if h >= ARCH_MAX_HEADS {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let sf_reg = NV_PDISP_SF_DP_LINKCTL_BASE + u32::from(h) * NV_PDISP_HEAD_STRIDE;
        let sf = read32_checked(io, sf_reg)?;
        io.write32(sf_reg, sf & !SF_DP_LINKCTL_ENABLE)?;
    }
    let s_off = u32::from(sor) * NV_PDISP_SOR_STRIDE;
    let j_off = u32::from(sublink) * NV_PDISP_SOR_SUBLINK_STRIDE;
    let lc_reg = NV_PDISP_SOR_DP_LINKCTL_BASE + s_off + j_off;
    let lc = read32_checked(io, lc_reg)?;
    io.write32(lc_reg, lc & SOR_DP_LINKCTL_TEARDOWN_MASK)?;

    // `[HIDDEN-580]` `_nv025750rm`: clear SOR_PROTOCOL_CTRL (`0x61C5E4`) bits `[2:0]`.
    let proto_reg = NV_PDISP_SOR_PROTOCOL_CTRL_BASE + s_off;
    let proto = read32_checked(io, proto_reg)?;
    io.write32(proto_reg, proto & !0x7)?;

    // Power down DP TX lanes (`SOR_DP_PADCTL[3:0] = 0`, `_nv025988rm`).
    let pad_reg = NV_PDISP_SOR_DP_PADCTL_BASE + s_off + j_off;
    let pad = read32_checked(io, pad_reg)?;
    io.write32(pad_reg, pad & !0xf)
}

/// Mutes (`mute = true`) or unmutes (`mute = false`) DisplayPort scanout via `[HIDDEN-580]`
/// `NV_PDISP_SF_DP_FLUSH(head)` (`0x616554 + h*0x800`, `_nv056452rm`) and polls `CNTL_TRIGGER`.
pub fn sf_dp_flush_v0300(
    io: &mut impl RegisterIo,
    head: u8,
    mute: bool,
    immediate: bool,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    if head >= ARCH_MAX_HEADS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = NV_PDISP_SF_DP_FLUSH_BASE + u32::from(head) * NV_PDISP_HEAD_STRIDE;
    let val = if mute { SF_DP_FLUSH_ENABLE } else { 0 }
        | if immediate {
            SF_DP_FLUSH_MODE_IMMEDIATE
        } else {
            0
        }
        | SF_DP_FLUSH_CNTL_TRIGGER;
    io.write32(reg, val)?;
    poll_mask_eq(io, reg, SF_DP_FLUSH_CNTL_TRIGGER, 0, delay_us)?;
    Ok(())
}

/// Serial Formatter DisplayPort SST timing configuration (`SF_DP_LINKCTL`/`MN`/`CONFIG`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SfDpConfig {
    pub lane_count: u8,
    pub enhanced_framing: bool,
    pub tu_size: u8,
    pub pixel_clock_khz: u32,
    pub link_rate: DpLinkRate,
    pub bpp: u8,
}

/// Validates that a DisplayPort SST stream (`pixel_clock_khz`, `bpp`) fits inside the
/// symbol capacity of `lane_count` lanes at `link_rate` (`pclk * bpp <= symbol_clk * lanes * 8`).
#[inline]
const fn dp_sst_fits_link_capacity(
    pixel_clock_khz: u32,
    bpp: u8,
    link_rate: DpLinkRate,
    lane_count: u8,
) -> bool {
    if pixel_clock_khz == 0 || bpp == 0 || dp_lane_mask(lane_count) == 0 {
        return false;
    }
    let req_bits_khz = (pixel_clock_khz as u64) * (bpp as u64);
    let cap_bits_khz = (link_rate.symbol_clk_khz() as u64) * (lane_count as u64) * 8;
    req_bits_khz <= cap_bits_khz
}

/// Programs `SF_DP_LINKCTL` (`0x616540`), `SF_DP_MN` (`0x61654C`), and `SF_DP_CONFIG` (`0x616550`)
/// for a DisplayPort SST stream on `head`.
///
/// Validates stream bandwidth against link capacity before enabling the formatter so an
/// over-capacity stream fails with `NvStatus::INVALID_ARGUMENT` rather than clamping TU symbols.
pub fn sf_dp_configure_v0300(
    io: &mut impl RegisterIo,
    head: u8,
    cfg: &SfDpConfig,
) -> Result<(), NvStatus> {
    let lane_mask = dp_lane_mask(cfg.lane_count);
    if head >= ARCH_MAX_HEADS
        || lane_mask == 0
        || cfg.tu_size == 0
        || cfg.tu_size > 64
        || !dp_sst_fits_link_capacity(cfg.pixel_clock_khz, cfg.bpp, cfg.link_rate, cfg.lane_count)
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let h_off = u32::from(head) * NV_PDISP_HEAD_STRIDE;

    let linkctl = SF_DP_LINKCTL_ENABLE
        | ((u32::from(cfg.tu_size) & 0x7f) << SF_DP_LINKCTL_TUSIZE_SHIFT)
        | if cfg.enhanced_framing {
            SF_DP_LINKCTL_ENHANCEDFRAME
        } else {
            0
        }
        | (lane_mask << SF_DP_LINKCTL_LANECOUNT_SHIFT);
    io.write32(NV_PDISP_SF_DP_LINKCTL_BASE + h_off, linkctl)?;

    // Compute active symbol count & fractional remainder per TU:
    //   ratio = (pclk_khz * bpp / 8) / (link_symbol_clk_khz * lane_count)
    //   active_scaled = floor(ratio * tu_size * 16) = (pclk_khz * bpp * tu_size * 2) / link_bw_khz
    let link_bw_khz = u64::from(cfg.link_rate.symbol_clk_khz()) * u64::from(cfg.lane_count);
    let req_bits_khz = u64::from(cfg.pixel_clock_khz) * u64::from(cfg.bpp);
    let active_scaled = (u128::from(req_bits_khz) * u128::from(cfg.tu_size) * 2u128
        / u128::from(link_bw_khz)) as u64;
    let active_count = ((active_scaled >> 4) as u32).min(u32::from(cfg.tu_size));
    let active_frac = (active_scaled & 0xf) as u32;
    let watermark = active_count.clamp(1, 63);

    io.write32(NV_PDISP_SF_DP_MN_BASE + h_off, 0)?;
    let sf_cfg = (watermark & 0x3f) | ((active_count & 0x7f) << 8) | ((active_frac & 0xf) << 16);
    io.write32(NV_PDISP_SF_DP_CONFIG_BASE + h_off, sf_cfg)
}

/// HDMI 2.0 SCDC 7-bit I2C slave address (`0x54`) and `TMDS_Config` register (`0x20`) bits.
pub const HDMI_SCDC_I2C_ADDR: u8 = 0x54;
pub const HDMI_SCDC_TMDS_CONFIG_REG: u8 = 0x20;
pub const HDMI_SCDC_SCRAMBLING_ENABLE: u8 = 1 << 0;
pub const HDMI_SCDC_TMDS_BIT_CLOCK_RATIO_40: u8 = 1 << 1;

/// Explicit HDMI 2.0 SCDC sink-configuration state for [`configure_hdmi_v0300`] and [`handle_sv2`].
///
/// Per HDMI 2.0 §10.4.1.7, switching the source SOR above 340 MHz into scrambled 1/4-clock
/// mode requires the sink's SCDC `TMDS_Config` (`0x54`, reg `0x20`) to be programmed first;
/// conversely, callers transitioning the same sink from high-rate (`> 340_000 kHz`) back to
/// low-rate (`<= 340_000 kHz`) must clear the sink's `TMDS_Config` (`0x00`) over I2C before
/// calling [`configure_hdmi_v0300`] / [`handle_sv2`] with [`HdmiScdcState::NotConfigured`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HdmiScdcState {
    /// Sink SCDC `TMDS_Config` is in its default/cleared unscrambled 1:10 TMDS state; valid for
    /// low-rate modes `<= 340_000 kHz`, while `> 340_000 kHz` is rejected with
    /// `NV_ERR_INVALID_STATE`.
    #[default]
    NotConfigured,
    /// Caller has already programmed the sink SCDC `TMDS_Config` I2C register for HDMI 2.0
    /// scrambling + 1:40 clock mode; valid for high-rate modes `> 340_000 kHz`, while
    /// `<= 340_000 kHz` is rejected with `NV_ERR_INVALID_STATE` until `TMDS_Config` is cleared.
    SinkConfigured,
}

impl HdmiScdcState {
    /// Returns `true` iff this SCDC state matches `pixel_clock_khz` (`SinkConfigured` for
    /// `> 340_000 kHz`, `NotConfigured` for `<= 340_000 kHz`).
    #[inline]
    pub const fn matches_pixel_clock(self, pixel_clock_khz: u32) -> bool {
        matches!(
            (self, pixel_clock_khz > 340_000),
            (Self::SinkConfigured, true) | (Self::NotConfigured, false)
        )
    }
}

/// Configures HDMI 1.4 / 2.0 on `v03_00` (`SF_HDMI_CTRL` `0x6165C0` + `SOR_HDMI2_CTRL` `0x61C5BC`).
///
/// - Modes `<= 340_000 kHz` require `scdc == HdmiScdcState::NotConfigured` (default unscrambled
///   sink, or a sink whose SCDC `TMDS_Config` has been cleared to `0x00` over I2C when leaving
///   high-rate mode) and write `SOR_HDMI2_CTRL = 0`.
/// - Modes `> 340_000 kHz` require `scdc == HdmiScdcState::SinkConfigured` so the source never
///   enables HDMI 2.0 scrambling + 1/4 clock mode while the sink remains unscrambled.
pub fn configure_hdmi_v0300(
    io: &mut impl RegisterIo,
    head: u8,
    sor: u8,
    pixel_clock_khz: u32,
    enable_audio: bool,
    scdc: HdmiScdcState,
) -> Result<(), NvStatus> {
    if head >= ARCH_MAX_HEADS || sor >= ARCH_MAX_SORS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    if !scdc.matches_pixel_clock(pixel_clock_khz) {
        return Err(NV_ERR_INVALID_STATE);
    }
    let h_off = u32::from(head) * NV_PDISP_HEAD_STRIDE;
    let s_off = u32::from(sor) * NV_PDISP_SOR_STRIDE;

    let sf_hdmi = SF_HDMI_CTRL_ENABLE
        | SF_HDMI_CTRL_REKEY_DEFAULT
        | SF_HDMI_CTRL_MAX_AC_PACKET_DEFAULT
        | if enable_audio { SF_HDMI_CTRL_AUDIO } else { 0 };
    io.write32(NV_PDISP_SF_HDMI_CTRL_BASE + h_off, sf_hdmi)?;

    let hdmi2 = if pixel_clock_khz > 340_000 {
        SOR_HDMI2_CTRL_SCRAMBLE | SOR_HDMI2_CTRL_CLOCK_MODE_DIV4 | SOR_HDMI2_CTRL_SCRAMBLE_AT_LOADV
    } else {
        0
    };
    io.write32(NV_PDISP_SOR_HDMI2_CTRL_BASE + s_off, hdmi2)
}

/// Normalizes a DisplayPort `(voltage_swing, pre_emphasis)` request so the combined drive level
/// satisfies `swing + preemph <= 3` (DP 1.2/1.4 §3.5.1.2 & Nouveau `nvkm_dp_train_drive`).
#[inline]
const fn normalize_dp_swing_preemph(req_swing: u8, req_preemph: u8) -> (u8, u8) {
    let preemph = if req_preemph > 3 { 3 } else { req_preemph };
    let max_swing = 3 - preemph;
    let swing = if req_swing > max_swing {
        max_swing
    } else {
        req_swing
    };
    (swing, preemph)
}

/// Computes the Clock Recovery (CR) AUX read wait in microseconds from DPCD `0x00000`
/// (`dpcd_rev`) and `0x0000E` (`TRAINING_AUX_RD_INTERVAL`), per DP 1.2/1.4 §3.5.1.2.1.
#[inline]
const fn dp_cr_wait_us(dpcd_rev: u8, rd_interval: u8) -> u32 {
    let code = rd_interval & 0x7f;
    if dpcd_rev >= 0x14 || code == 0 {
        100
    } else {
        let clamped = if code > 4 { 4 } else { code };
        (clamped as u32) * 4_000
    }
}

/// Computes the Channel Equalization (EQ) AUX read wait in microseconds from DPCD `0x0000E`
/// (`TRAINING_AUX_RD_INTERVAL`), per DP 1.2/1.4 §3.5.1.2.2 (`0 => 400 us`, `1 => 4 ms`, ...).
#[inline]
const fn dp_eq_wait_us(rd_interval: u8) -> u32 {
    let code = rd_interval & 0x7f;
    if code == 0 {
        400
    } else {
        let clamped = if code > 4 { 4 } else { code };
        (clamped as u32) * 4_000
    }
}

/// Maps DP 1.4 `(voltage_swing 0..=3, preemphasis 0..=3)` to Volta SOR analog drive current
/// and pre-emphasis register bytes.
const fn dp_swing_preemph_to_sor(swing: u8, preemph: u8) -> (u8, u8) {
    let s = if swing > 3 { 3 } else { swing };
    let p = if preemph > 3 { 3 } else { preemph };
    let drive = match (s, p) {
        (0, 0) => 0x13,
        (0, 1) => 0x19,
        (0, 2) => 0x1e,
        (0, _) => 0x28,
        (1, 0) => 0x19,
        (1, 1) => 0x1e,
        (1, _) => 0x28,
        (2, 0) => 0x1e,
        (2, _) => 0x28,
        _ => 0x30,
    };
    let pe = match p {
        0 => 0x00,
        1 => 0x09,
        2 => 0x13,
        _ => 0x20,
    };
    (drive, pe)
}

/// Parameters for DisplayPort 1.4 Clock Recovery (CR) + Channel Equalization (EQ) training.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpTrainParams {
    pub aux_arch: DpAuxArch,
    pub aux_port: u8,
    pub sor: u8,
    pub sublink: u8,
    pub is_lane_swapped: bool,
    pub link_rate: DpLinkRate,
    pub lane_count: u8,
    pub enhanced_framing: bool,
    pub tps3_supported: bool,
    pub tps4_supported: bool,
}

/// Outcome of a completed [`train_dp_link_v0300`] sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpTrainResult {
    pub link_rate: DpLinkRate,
    pub lane_count: u8,
    pub eq_pattern: DpTrainingPattern,
    pub cr_iterations: u8,
    pub eq_iterations: u8,
    pub swing: [u8; 4],
    pub preemph: [u8; 4],
}

fn apply_dp_training_levels(
    io: &mut impl RegisterIo,
    params: &DpTrainParams,
    swing: &[u8; 4],
    preemph: &[u8; 4],
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let mut drive = [0u8; 4];
    let mut pe_reg = [0u8; 4];
    let mut dpcd_lanes = [0u8; 4];
    for i in 0..4usize {
        let (s, p) = normalize_dp_swing_preemph(swing[i], preemph[i]);
        let (d, pe) = dp_swing_preemph_to_sor(s, p);
        drive[i] = d;
        pe_reg[i] = pe;
        // Per DP 1.4 Table 2-99, MAX_SWING_REACHED (bit 2) and MAX_PRE_EMPHASIS_REACHED
        // (bit 5) reflect the normalized per-level ceiling (`swing + preemph == 3`).
        let max_s = if s >= 3 - p { 0x04 } else { 0 };
        let max_p = if p >= 3 - s { 0x20 } else { 0 };
        dpcd_lanes[i] = (s & 0x3) | max_s | ((p & 0x3) << 3) | max_p;
    }
    sor_write_dp_lane_electrical(
        io,
        params.sor,
        params.sublink,
        params.is_lane_swapped,
        drive,
        pe_reg,
        [0; 4],
    )?;
    dp_aux_write_arch(
        io,
        params.aux_arch,
        params.aux_port,
        0x00103,
        &dpcd_lanes[..usize::from(params.lane_count)],
        delay_us,
    )?;
    Ok(())
}

fn update_adjust_from_dpcd(
    lane_count: u8,
    adj0_1: u8,
    adj2_3: u8,
    swing: &mut [u8; 4],
    preemph: &mut [u8; 4],
) {
    let reqs = [
        (adj0_1 & 0x3, (adj0_1 >> 2) & 0x3),
        ((adj0_1 >> 4) & 0x3, (adj0_1 >> 6) & 0x3),
        (adj2_3 & 0x3, (adj2_3 >> 2) & 0x3),
        ((adj2_3 >> 4) & 0x3, (adj2_3 >> 6) & 0x3),
    ];
    for i in 0..usize::from(lane_count).min(4) {
        let (s, p) = normalize_dp_swing_preemph(reqs[i].0, reqs[i].1);
        swing[i] = s;
        preemph[i] = p;
    }
}

fn read_dp_training_status_6(
    io: &mut impl RegisterIo,
    params: &DpTrainParams,
    delay_us: &mut impl FnMut(u32),
) -> Result<[u8; 6], NvStatus> {
    let mut status_buf = [0u8; 6];
    let n = dp_aux_read_arch(
        io,
        params.aux_arch,
        params.aux_port,
        0x00202,
        &mut status_buf,
        delay_us,
    )?;
    if n != status_buf.len() {
        return Err(NV_ERR_INVALID_DATA);
    }
    Ok(status_buf)
}

fn train_dp_cr_and_eq(
    io: &mut impl RegisterIo,
    params: &DpTrainParams,
    cr_wait_us: u32,
    eq_wait_us: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<DpTrainResult, NvStatus> {
    let mut swing = [0u8; 4];
    let mut preemph = [0u8; 4];

    // Phase 1: Clock Recovery (TPS1).
    sor_set_dp_tpg(
        io,
        params.sor,
        params.sublink,
        DpTrainingPattern::Tps1,
        params.lane_count,
    )?;
    dp_aux_write_arch(
        io,
        params.aux_arch,
        params.aux_port,
        0x00102,
        &[DpTrainingPattern::Tps1.dpcd_training_pattern_byte()],
        delay_us,
    )?;

    let mut cr_ok = false;
    let mut cr_iterations = 0u8;
    for iter in 1..=10u8 {
        cr_iterations = iter;
        apply_dp_training_levels(io, params, &swing, &preemph, delay_us)?;
        delay_us(cr_wait_us);
        let status_buf = read_dp_training_status_6(io, params, delay_us)?;
        if is_cr_done(params.lane_count, status_buf[0], status_buf[1]) {
            cr_ok = true;
            break;
        }
        update_adjust_from_dpcd(
            params.lane_count,
            status_buf[4],
            status_buf[5],
            &mut swing,
            &mut preemph,
        );
    }
    if !cr_ok {
        return Err(NV_ERR_INVALID_DATA);
    }

    // Phase 2: Channel Equalization (TPS4 for HBR3, else TPS3 for HBR2+, else TPS2).
    let eq_pattern = if params.link_rate == DpLinkRate::Hbr3 && params.tps4_supported {
        DpTrainingPattern::Tps4
    } else if matches!(params.link_rate, DpLinkRate::Hbr2 | DpLinkRate::Hbr3)
        && params.tps3_supported
    {
        DpTrainingPattern::Tps3
    } else {
        DpTrainingPattern::Tps2
    };
    sor_set_dp_tpg(
        io,
        params.sor,
        params.sublink,
        eq_pattern,
        params.lane_count,
    )?;
    dp_aux_write_arch(
        io,
        params.aux_arch,
        params.aux_port,
        0x00102,
        &[eq_pattern.dpcd_training_pattern_byte()],
        delay_us,
    )?;

    let mut eq_ok = false;
    let mut eq_iterations = 0u8;
    for iter in 1..=6u8 {
        eq_iterations = iter;
        apply_dp_training_levels(io, params, &swing, &preemph, delay_us)?;
        delay_us(eq_wait_us);
        let status_buf = read_dp_training_status_6(io, params, delay_us)?;
        if !is_cr_done(params.lane_count, status_buf[0], status_buf[1]) {
            break;
        }
        if is_link_trained(
            params.lane_count,
            status_buf[0],
            status_buf[1],
            status_buf[2],
        ) {
            eq_ok = true;
            break;
        }
        update_adjust_from_dpcd(
            params.lane_count,
            status_buf[4],
            status_buf[5],
            &mut swing,
            &mut preemph,
        );
    }

    if !eq_ok {
        return Err(NV_ERR_INVALID_DATA);
    }

    Ok(DpTrainResult {
        link_rate: params.link_rate,
        lane_count: params.lane_count,
        eq_pattern,
        cr_iterations,
        eq_iterations,
        swing,
        preemph,
    })
}

fn exit_dp_training_patterns(
    io: &mut impl RegisterIo,
    params: &DpTrainParams,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let src_res = sor_set_dp_tpg(
        io,
        params.sor,
        params.sublink,
        DpTrainingPattern::None,
        params.lane_count,
    );
    if src_res == Err(NV_ERR_GPU_IS_LOST) {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    let sink_res = dp_aux_write_arch(
        io,
        params.aux_arch,
        params.aux_port,
        0x00102,
        &[0x00],
        delay_us,
    );
    match (src_res, sink_res) {
        (Ok(()), Ok(_)) => Ok(()),
        (_, Err(NV_ERR_GPU_IS_LOST)) => Err(NV_ERR_GPU_IS_LOST),
        (Err(e), _) => Err(e),
        (Ok(()), Err(e)) => Err(e),
    }
}

/// Structured failure outcome for [`train_dp_link_v0300_checked`], distinguishing:
/// - [`Self::Clean`]: aborted before modifying sink DPCD link config (`0x00100`/`0x00101`) with
///   source setup cleanly unwound (a pre-existing active link remains untouched),
/// - [`Self::SinkLinkModified`]: sink DPCD `0x00100`/`0x00101` was written (or may have been
///   written on timeout) before CR/EQ failed, while training-pattern exit and source unwind both
///   succeeded (safe to retry/fall back, but any previous active route is no longer valid and
///   must be marked untrained unless a subsequent training succeeds),
/// - [`Self::CleanupFailed`]: exiting training patterns or unwinding source setup failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpTrainError {
    /// Parameter validation failed, or failure occurred before writing sink DPCD `0x00100`/`0x00101`
    /// and any modified source setup was cleanly unwound.
    Clean(NvStatus),
    /// Training failed after sink DPCD `0x00100`/`0x00101` was written (or timed out), while
    /// pattern exit (when entered) and source unwind were both confirmed. Callers may attempt a
    /// fallback rate, but must NOT treat a previously trained link as still usable if no
    /// subsequent training succeeds.
    SinkLinkModified(NvStatus),
    /// Training or bring-up failed with `train_err`, AND exiting training patterns or unwinding
    /// newly enabled source state failed with `cleanup_err`.
    CleanupFailed {
        train_err: NvStatus,
        cleanup_err: NvStatus,
    },
}

impl DpTrainError {
    /// Maps this structured error into an [`NvStatus`]: preserves `NV_ERR_GPU_IS_LOST` if either
    /// error observed GPU loss, returns `NvStatus::STATE_IN_USE` for unconfirmed cleanup (so a
    /// training timeout with failed exit/unwind is distinct from a clean timeout), or `e`.
    #[inline]
    pub const fn into_status(self) -> NvStatus {
        match self {
            Self::Clean(e) | Self::SinkLinkModified(e) => e,
            Self::CleanupFailed {
                train_err,
                cleanup_err,
            } => {
                if train_err.0 == NV_ERR_GPU_IS_LOST.0 || cleanup_err.0 == NV_ERR_GPU_IS_LOST.0 {
                    NV_ERR_GPU_IS_LOST
                } else {
                    NvStatus::STATE_IN_USE
                }
            }
        }
    }
}

#[derive(Default)]
struct DpSourceSetupTrack {
    prev_pad: Option<u32>,
    prev_linkctl: Option<u32>,
    prev_spare: Option<u32>,
    prev_clk_sor: Option<u32>,
}

impl DpSourceSetupTrack {
    #[inline]
    const fn has_changes(&self) -> bool {
        self.prev_pad.is_some()
            || self.prev_linkctl.is_some()
            || self.prev_spare.is_some()
            || self.prev_clk_sor.is_some()
    }
}

fn restore_dp_reg(
    io: &mut impl RegisterIo,
    reg: u32,
    prev: Option<u32>,
    first_err: &mut Option<NvStatus>,
) -> Result<(), NvStatus> {
    if let Some(v) = prev {
        match io.write32(reg, v) {
            Ok(()) => {}
            Err(NV_ERR_GPU_IS_LOST) => return Err(NV_ERR_GPU_IS_LOST),
            Err(e) => {
                if first_err.is_none() {
                    *first_err = Some(e);
                }
            }
        }
    }
    Ok(())
}

fn unwind_dp_source_setup(
    io: &mut impl RegisterIo,
    params: &DpTrainParams,
    track: &DpSourceSetupTrack,
) -> Result<(), NvStatus> {
    let s_off = u32::from(params.sor) * NV_PDISP_SOR_STRIDE;
    let j_off = u32::from(params.sublink) * NV_PDISP_SOR_SUBLINK_STRIDE;
    let mut first_err: Option<NvStatus> = None;

    restore_dp_reg(
        io,
        NV_PDISP_SOR_DP_LINKCTL_BASE + s_off + j_off,
        track.prev_linkctl,
        &mut first_err,
    )?;
    restore_dp_reg(
        io,
        NV_PDISP_FE_CMGR_CLK_SOR_BASE + s_off,
        track.prev_clk_sor,
        &mut first_err,
    )?;
    restore_dp_reg(
        io,
        NV_PDISP_SOR_DP_PADCTL_BASE + s_off + j_off,
        track.prev_pad,
        &mut first_err,
    )?;
    restore_dp_reg(
        io,
        NV_PDISP_SOR_DP_SPARE_BASE + s_off + j_off,
        track.prev_spare,
        &mut first_err,
    )?;
    match first_err {
        None => Ok(()),
        Some(e) => Err(e),
    }
}

fn finish_dp_train_failure(
    io: &mut impl RegisterIo,
    params: &DpTrainParams,
    track: &DpSourceSetupTrack,
    exit_patterns: bool,
    sink_link_modified: bool,
    train_err: NvStatus,
    delay_us: &mut impl FnMut(u32),
) -> DpTrainError {
    if train_err == NV_ERR_GPU_IS_LOST {
        return if exit_patterns || sink_link_modified || track.has_changes() {
            DpTrainError::CleanupFailed {
                train_err: NV_ERR_GPU_IS_LOST,
                cleanup_err: NV_ERR_GPU_IS_LOST,
            }
        } else {
            DpTrainError::Clean(NV_ERR_GPU_IS_LOST)
        };
    }
    let exit_res = if exit_patterns {
        exit_dp_training_patterns(io, params, delay_us)
    } else {
        Ok(())
    };
    if exit_res == Err(NV_ERR_GPU_IS_LOST) {
        return DpTrainError::CleanupFailed {
            train_err,
            cleanup_err: NV_ERR_GPU_IS_LOST,
        };
    }
    let unwind_res = unwind_dp_source_setup(io, params, track);
    match (exit_res, unwind_res) {
        (Ok(()), Ok(())) => {
            if sink_link_modified {
                DpTrainError::SinkLinkModified(train_err)
            } else {
                DpTrainError::Clean(train_err)
            }
        }
        (_, Err(NV_ERR_GPU_IS_LOST)) => DpTrainError::CleanupFailed {
            train_err,
            cleanup_err: NV_ERR_GPU_IS_LOST,
        },
        (Err(cleanup_err), _) | (Ok(()), Err(cleanup_err)) => DpTrainError::CleanupFailed {
            train_err,
            cleanup_err,
        },
    }
}

/// Runs the full DisplayPort 1.4 CR + EQ link training state machine on Volta `v03_00`
/// using [`crate::gpu::dp_aux`] and SOR registers (`_nv057062rm`, `_nv056935rm`, `_nv057084rm`,
/// `_nv056917rm`, `_nv056981rm`), returning [`DpTrainError`] so callers can distinguish clean
/// aborts from unconfirmed pattern-exit or source-unwind failures.
pub fn train_dp_link_v0300_checked(
    io: &mut impl RegisterIo,
    params: &DpTrainParams,
    delay_us: &mut impl FnMut(u32),
) -> Result<DpTrainResult, DpTrainError> {
    let lane_mask = dp_lane_mask(params.lane_count);
    if params.sor >= ARCH_MAX_SORS
        || params.sublink >= 2
        || lane_mask == 0
        || params.aux_arch.port_base(params.aux_port).is_none()
    {
        return Err(DpTrainError::Clean(NvStatus::INVALID_ARGUMENT));
    }
    let s_off = u32::from(params.sor) * NV_PDISP_SOR_STRIDE;
    let j_off = u32::from(params.sublink) * NV_PDISP_SOR_SUBLINK_STRIDE;
    let mut track = DpSourceSetupTrack::default();

    // 1. Power on SOR, enable DP TX pads, run lane sequencer, lock SOR PLL, enable DP_LINKCTL.
    sor_power_on_v0300(io, params.sor, delay_us).map_err(DpTrainError::Clean)?;
    let spare_reg = NV_PDISP_SOR_DP_SPARE_BASE + s_off + j_off;
    let spare = read32_checked(io, spare_reg).map_err(DpTrainError::Clean)?;
    io.write32(
        spare_reg,
        (spare & !SOR_DP_SPARE_PANEL_INTERNAL) | SOR_DP_SPARE_SEQ_ENABLE,
    )
    .map_err(DpTrainError::Clean)?;
    track.prev_spare = Some(spare);

    let setup_res: Result<(), NvStatus> = (|| {
        let pad_reg = NV_PDISP_SOR_DP_PADCTL_BASE + s_off + j_off;
        let prev_pad = read32_checked(io, pad_reg)?;
        io.write32(
            pad_reg,
            (prev_pad & !0xf) | lane_mask | SOR_DP_PADCTL_TX_PU_ENABLE,
        )?;
        track.prev_pad = Some(prev_pad);

        sor_lane_sequencer_v0300(io, params.sor, true, 0, delay_us)?;
        // Program source CMGR SOR link speed (`FE_CMGR_CLK_SOR[22:18]`) to match
        // `params.link_rate` before locking the SOR PLL and training the sink.
        let clk_sor_reg = NV_PDISP_FE_CMGR_CLK_SOR_BASE + s_off;
        let cur_clk_sor = read32_checked(io, clk_sor_reg)?;
        let next_clk_sor =
            (cur_clk_sor & !(0x1f << 18)) | (u32::from(params.link_rate.code()) << 18);
        io.write32(clk_sor_reg, next_clk_sor)?;
        track.prev_clk_sor = Some(cur_clk_sor);

        sor_init_pll_and_wait_lock_v0300(io, params.sor, params.sublink, delay_us)?;
        let linkctl_reg = NV_PDISP_SOR_DP_LINKCTL_BASE + s_off + j_off;
        let prev_linkctl = read32_checked(io, linkctl_reg)?;
        let linkctl = SOR_DP_LINKCTL_ENABLE
            | if params.enhanced_framing {
                SOR_DP_LINKCTL_ENHANCEDFRAME
            } else {
                0
            }
            | (lane_mask << SOR_DP_LINKCTL_LANECOUNT_SHIFT);
        io.write32(linkctl_reg, linkctl)?;
        track.prev_linkctl = Some(prev_linkctl);
        Ok(())
    })();
    if let Err(e) = setup_res {
        return Err(finish_dp_train_failure(
            io, params, &track, false, false, e, delay_us,
        ));
    }

    // 2. Wake DP sink (D0), read receiver DPCD_REV (`0x00000`) & TRAINING_AUX_RD_INTERVAL
    //    (`0x0000E`), and write LINK_BW_SET + LANE_COUNT_SET.
    let mut sink_link_modified = false;
    let (cr_wait_us, eq_wait_us) = match dp_aux_write_arch(
        io,
        params.aux_arch,
        params.aux_port,
        0x00600,
        &[0x01],
        delay_us,
    )
    .and_then(|_| {
        let mut dpcd_caps = [0u8; 15];
        let caps_n = dp_aux_read_arch(
            io,
            params.aux_arch,
            params.aux_port,
            0x00000,
            &mut dpcd_caps,
            delay_us,
        )?;
        if caps_n != dpcd_caps.len() {
            return Err(NV_ERR_INVALID_DATA);
        }
        let lane_cfg = params.lane_count | if params.enhanced_framing { 0x80 } else { 0 };
        match dp_aux_write_arch_tracked(
            io,
            params.aux_arch,
            params.aux_port,
            0x00100,
            &[params.link_rate.code(), lane_cfg],
            delay_us,
        ) {
            Ok(_) => {
                sink_link_modified = true;
            }
            Err(e) => {
                if e.may_have_modified_sink() {
                    sink_link_modified = true;
                }
                return Err(e.status);
            }
        }
        Ok((
            dp_cr_wait_us(dpcd_caps[0], dpcd_caps[0x0e]),
            dp_eq_wait_us(dpcd_caps[0x0e]),
        ))
    }) {
        Ok(waits) => waits,
        Err(e) => {
            return Err(finish_dp_train_failure(
                io,
                params,
                &track,
                false,
                sink_link_modified,
                e,
                delay_us,
            ));
        }
    };

    // 3. Run CR + EQ and unconditionally exit training mode on both SOR and DPCD.
    match train_dp_cr_and_eq(io, params, cr_wait_us, eq_wait_us, delay_us) {
        Ok(res) => match exit_dp_training_patterns(io, params, delay_us) {
            Ok(()) => Ok(res),
            Err(NV_ERR_GPU_IS_LOST) => Err(DpTrainError::CleanupFailed {
                train_err: NV_ERR_GPU_IS_LOST,
                cleanup_err: NV_ERR_GPU_IS_LOST,
            }),
            Err(exit_err) => {
                let cleanup_err = match unwind_dp_source_setup(io, params, &track) {
                    Ok(()) => exit_err,
                    Err(unwind_err) => unwind_err,
                };
                Err(DpTrainError::CleanupFailed {
                    train_err: exit_err,
                    cleanup_err,
                })
            }
        },
        Err(train_err) => Err(finish_dp_train_failure(
            io, params, &track, true, true, train_err, delay_us,
        )),
    }
}

/// Runs the full DisplayPort 1.4 CR + EQ link training state machine on Volta `v03_00`
/// using [`crate::gpu::dp_aux`] and SOR registers (`_nv057062rm`, `_nv056935rm`, `_nv057084rm`,
/// `_nv056917rm`, `_nv056981rm`).
///
/// Validates the SOR, sublink, lane count, and AUX port before touching hardware, requires
/// fresh 6-byte DPCD status reads (`0x00202..0x00207`) on every poll, restores normal video
/// mode (`SOR_DP_TPG = None`, `DPCD 0x00102 = 0x00`), and unwinds newly enabled source link
/// state (`SOR_DP_LINKCTL`, `SOR_DP_PADCTL`) on recoverable failures. Returns
/// `NvStatus::STATE_IN_USE` (or `NV_ERR_GPU_IS_LOST`) if pattern exit or source unwind could
/// not be confirmed; use [`train_dp_link_v0300_checked`] to inspect both errors directly.
pub fn train_dp_link_v0300(
    io: &mut impl RegisterIo,
    params: &DpTrainParams,
    delay_us: &mut impl FnMut(u32),
) -> Result<DpTrainResult, NvStatus> {
    train_dp_link_v0300_checked(io, params, delay_us).map_err(DpTrainError::into_status)
}

// ============================================================================
// 14. Supervisor (`SV1` / `SV2` / `SV3`) State Machine (`_nv024212rm`, `_nv022943rm`)
// ============================================================================

/// Per-head Core ASSY vs ARMED and `SUPERVISOR_HEAD(h)` snapshot captured during SV handling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SupervisorHeadState {
    pub sv_head_raw: u32,
    pub assy_pclk_hz: u32,
    pub armed_pclk_hz: u32,
    pub assy_raster_w: u16,
    pub assy_raster_h: u16,
    pub armed_raster_w: u16,
    pub armed_raster_h: u16,
    pub assy_cursor_enabled: bool,
    pub assy_sor_mask: u8,
    pub armed_sor_mask: u8,
    pub assy_sor_protocol: u8,
    pub armed_sor_protocol: u8,
}

impl SupervisorHeadState {
    #[inline]
    pub const fn will_blank(&self) -> bool {
        (self.sv_head_raw & SV_HEAD_WILL_BLANK) != 0
    }
    #[inline]
    pub const fn will_shutdown(&self) -> bool {
        (self.sv_head_raw & SV_HEAD_WILL_SHUTDOWN) != 0
    }
    #[inline]
    pub const fn will_change_vpll(&self) -> bool {
        (self.sv_head_raw & SV_HEAD_WILL_CHANGE_VPLL) != 0
    }
    #[inline]
    pub const fn is_attaching(&self) -> bool {
        self.armed_sor_mask == 0 && self.assy_sor_mask != 0
    }
    #[inline]
    pub const fn is_detaching(&self) -> bool {
        self.armed_sor_mask != 0 && self.assy_sor_mask == 0
    }
    #[inline]
    pub const fn assy_pclk_khz(&self) -> u32 {
        self.assy_pclk_hz / 1000
    }
}

/// Complete `SUPERVISOR_MAIN` + `SUPERVISOR_HEAD` + Core ASSY/ARMED state snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SupervisorState {
    pub main_raw: u32,
    pub mode_switch: bool,
    pub num_heads: u8,
    pub num_sors: u8,
    pub num_windows: u8,
    pub heads: [SupervisorHeadState; GV100_MAX_HEADS],
    pub assy_win_owner: [u8; GV100_MAX_WINDOWS],
    pub armed_win_owner: [u8; GV100_MAX_WINDOWS],
    pub assy_sor_ctrl: [u32; GV100_MAX_SORS],
    pub armed_sor_ctrl: [u32; GV100_MAX_SORS],
}

/// Board-level routing metadata for one SOR used by [`handle_sv2`] and [`handle_sv3`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SorRouteHint {
    pub pad_link: u8,
    pub dp_link_rate: DpLinkRate,
    pub dp_lane_count: u8,
    pub enhanced_framing: bool,
    pub enable_hdmi_audio: bool,
    /// Must be [`HdmiScdcState::SinkConfigured`] before [`handle_sv2`] enables HDMI 2.0
    /// (>340 MHz) scrambling + 1/4 clock mode on this SOR.
    pub hdmi_scdc: HdmiScdcState,
}

impl Default for SorRouteHint {
    fn default() -> Self {
        Self {
            pad_link: 0,
            dp_link_rate: DpLinkRate::Hbr2,
            dp_lane_count: 4,
            enhanced_framing: true,
            enable_hdmi_audio: false,
            hdmi_scdc: HdmiScdcState::NotConfigured,
        }
    }
}

/// Context passed into [`handle_sv1`], [`handle_sv2`], and [`handle_sv3`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SupervisorContext {
    pub total_ihub_entries: u16,
    pub sor_routes: [SorRouteHint; GV100_MAX_SORS],
}

#[inline]
const fn is_dp_protocol(proto: u32) -> bool {
    proto == SOR_PROTOCOL_DP_A || proto == SOR_PROTOCOL_DP_B
}

#[inline]
const fn is_tmds_protocol(proto: u32) -> bool {
    proto == SOR_PROTOCOL_SINGLE_TMDS_A
        || proto == SOR_PROTOCOL_SINGLE_TMDS_B
        || proto == SOR_PROTOCOL_DUAL_TMDS
}

/// Reads `NV_PDISP_FE_SUPERVISOR_MAIN` (`0x6107A8`), `SUPERVISOR_HEAD(h)` (`0x6107AC+h*4`),
/// and Core ASSY (`0x680000+M`) / ARMED (`0x688000+M`) pclk, raster, cursor, window, and SOR
/// routing directly into `state` without placing a `SupervisorState` copy on the stack.
#[inline(never)]
pub fn read_supervisor_state_into(
    io: &mut impl RegisterIo,
    num_heads: u8,
    num_sors: u8,
    num_windows: u8,
    state: &mut SupervisorState,
) -> Result<(), NvStatus> {
    let nh = usize::from(num_heads).min(GV100_MAX_HEADS);
    let ns = usize::from(num_sors).min(GV100_MAX_SORS);
    let nw = usize::from(num_windows).min(GV100_MAX_WINDOWS);

    let main_raw = read32_checked(io, NV_PDISP_FE_SUPERVISOR_MAIN)?;
    state.main_raw = main_raw;
    state.mode_switch = (main_raw & SUPERVISOR_MAIN_MODE_SWITCH) != 0;
    state.num_heads = nh as u8;
    state.num_sors = ns as u8;
    state.num_windows = nw as u8;
    for slot in state.heads.iter_mut() {
        *slot = SupervisorHeadState::default();
    }
    for s in 0..GV100_MAX_SORS {
        state.assy_sor_ctrl[s] = 0;
        state.armed_sor_ctrl[s] = 0;
    }
    for w in 0..GV100_MAX_WINDOWS {
        state.assy_win_owner[w] = WIN_OWNER_NONE as u8;
        state.armed_win_owner[w] = WIN_OWNER_NONE as u8;
    }

    for (h, head_slot) in state.heads.iter_mut().enumerate().take(nh) {
        let hb = nvdisp_pushbuf::head_base(false, h as u32);
        let sv_h = read32_checked(io, NV_PDISP_FE_SUPERVISOR_HEAD_BASE + (h as u32) * 4)?;
        let assy_pclk =
            read32_checked(io, CORE_ASSY_BASE + hb + HEAD_SET_PIXEL_CLOCK_FREQ)? & 0x7fff_ffff;
        let armed_pclk =
            read32_checked(io, CORE_ARMED_BASE + hb + HEAD_SET_PIXEL_CLOCK_FREQ)? & 0x7fff_ffff;
        let assy_raster = read32_checked(io, CORE_ASSY_BASE + hb + HEAD_SET_RASTER_SIZE)?;
        let armed_raster = read32_checked(io, CORE_ARMED_BASE + hb + HEAD_SET_RASTER_SIZE)?;
        let assy_curs = read32_checked(io, CORE_ASSY_BASE + hb + HEAD_SET_CONTROL_CURSOR)?;

        head_slot.sv_head_raw = sv_h;
        head_slot.assy_pclk_hz = assy_pclk;
        head_slot.armed_pclk_hz = armed_pclk;
        head_slot.assy_raster_w = (assy_raster & 0x7fff) as u16;
        head_slot.assy_raster_h = ((assy_raster >> 16) & 0x7fff) as u16;
        head_slot.armed_raster_w = (armed_raster & 0x7fff) as u16;
        head_slot.armed_raster_h = ((armed_raster >> 16) & 0x7fff) as u16;
        head_slot.assy_cursor_enabled = (assy_curs & 0x8000_0000) != 0;
        head_slot.assy_sor_mask = 0;
        head_slot.armed_sor_mask = 0;
        head_slot.assy_sor_protocol = 0;
        head_slot.armed_sor_protocol = 0;
    }

    for s in 0..ns {
        let off = nvdisp_pushbuf::sor_set_control_off(s as u32);
        let ac = read32_checked(io, CORE_ASSY_BASE + off)?;
        let rc = read32_checked(io, CORE_ARMED_BASE + off)?;
        state.assy_sor_ctrl[s] = ac;
        state.armed_sor_ctrl[s] = rc;

        let assy_owners = (ac & 0xff) as u8;
        let armed_owners = (rc & 0xff) as u8;
        let assy_proto = ((ac >> 8) & 0xf) as u8;
        let armed_proto = ((rc >> 8) & 0xf) as u8;
        for (h, head_slot) in state.heads.iter_mut().enumerate().take(nh) {
            if ((assy_owners >> h) & 1) != 0 {
                head_slot.assy_sor_mask |= 1u8 << s;
                head_slot.assy_sor_protocol = assy_proto;
            }
            if ((armed_owners >> h) & 1) != 0 {
                head_slot.armed_sor_mask |= 1u8 << s;
                head_slot.armed_sor_protocol = armed_proto;
            }
        }
    }

    for w in 0..nw {
        let off = nvdisp_pushbuf::win_set_control_off(w as u32);
        state.assy_win_owner[w] = (read32_checked(io, CORE_ASSY_BASE + off)? & 0xf) as u8;
        state.armed_win_owner[w] = (read32_checked(io, CORE_ARMED_BASE + off)? & 0xf) as u8;
    }

    Ok(())
}

/// Reads `NV_PDISP_FE_SUPERVISOR_MAIN` (`0x6107A8`), `SUPERVISOR_HEAD(h)` (`0x6107AC+h*4`),
/// and Core ASSY (`0x680000+M`) / ARMED (`0x688000+M`) pclk, raster, cursor, window, and SOR routing.
pub fn read_supervisor_state(
    io: &mut impl RegisterIo,
    num_heads: u8,
    num_sors: u8,
    num_windows: u8,
) -> Result<SupervisorState, NvStatus> {
    let mut state = SupervisorState::default();
    read_supervisor_state_into(io, num_heads, num_sors, num_windows, &mut state)?;
    Ok(state)
}

/// Triggers `NV_PDISP_FE_SUPERVISOR_MAIN.RESTART` (`WR32(0x6107A8, 0x8000_0000)`) and polls
/// until bit 31 clears (`[BIN-580]` `_nv024212rm`).
pub fn restart_supervisor(
    io: &mut impl RegisterIo,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    io.write32(NV_PDISP_FE_SUPERVISOR_MAIN, SUPERVISOR_MAIN_RESTART)?;
    poll_mask_eq(
        io,
        NV_PDISP_FE_SUPERVISOR_MAIN,
        SUPERVISOR_MAIN_RESTART,
        0,
        delay_us,
    )?;
    Ok(())
}

/// Handles `SV1` (Pre-Modeset): masks RG underflow on transitioning heads, flushes/mutes
/// detaching DP heads, reduces IHUB pools for detaching windows, and restarts supervisor.
pub fn handle_sv1(
    io: &mut impl RegisterIo,
    state: &SupervisorState,
    ctx: &SupervisorContext,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let nh = usize::from(state.num_heads).min(GV100_MAX_HEADS);
    let nw = usize::from(state.num_windows).min(GV100_MAX_WINDOWS);

    let mut mask_underflow = 0u32;
    for (h, hs) in state.heads.iter().enumerate().take(nh) {
        if hs.will_blank() || hs.will_shutdown() || hs.is_detaching() {
            mask_underflow |= 1u32 << h;
            if hs.armed_sor_mask != 0 && is_dp_protocol(u32::from(hs.armed_sor_protocol)) {
                sf_dp_flush_v0300(io, h as u8, true, false, delay_us)?;
            }
        }
    }
    if mask_underflow != 0 {
        io.write32(NV_PDISP_FE_EVT_EN_CLR_ERROR_DISP, mask_underflow)?;
        io.write32(NV_PDISP_FE_EVT_STAT_ERROR_DISP, mask_underflow)?;
    }

    // Pre-modeset IHUB pool shrink for windows being detached (`_nv039033rm`).
    let mut detaching_win = false;
    let mut keep_win_mask = 0u8;
    for w in 0..nw {
        let armed = state.armed_win_owner[w] != WIN_OWNER_NONE as u8;
        let assy = state.assy_win_owner[w] != WIN_OWNER_NONE as u8;
        if armed && !assy {
            detaching_win = true;
        }
        if armed && assy {
            keep_win_mask |= 1u8 << w;
        }
    }
    if detaching_win && ctx.total_ihub_entries > 0 {
        let mut curs_mask = 0u8;
        for (h, hs) in state.heads.iter().enumerate().take(nh) {
            if hs.assy_cursor_enabled && !hs.is_detaching() {
                curs_mask |= 1u8 << h;
            }
        }
        let plan = compute_ihub_plan_v0300(
            ctx.total_ihub_entries,
            keep_win_mask,
            curs_mask,
            state.num_windows,
            state.num_heads,
        )?;
        program_ihub_v0300(io, &plan, delay_us)?;
    }

    restart_supervisor(io, delay_us)
}

/// Pure upfront validation of an SV2 supervisor state & route context shared between
/// pre-SCDC kernel callers (`check_hdmi_scdc = false`, before mutating sink SCDC over I2C)
/// and [`handle_sv2`] (`check_hdmi_scdc = true`, reusing the computed [`IhubPlanV0300`]):
/// - Rejects invalid detaching-route pad links or out-of-range armed DP heads.
/// - Rejects unsupported attached protocols (e.g. LVDS code `0x0`).
/// - Rejects multi-head DP SOR owner masks, out-of-range or colliding active pad links,
///   duplicate DP head routes, in-place active DP SOR retargets, over-capacity DP SST streams,
///   unsolvable VPLL pixel clocks, insufficient IHUB mempool capacity, and (when
///   `check_hdmi_scdc` is true) HDMI SCDC clock mismatches.
pub fn preflight_sv2_v0300(
    state: &SupervisorState,
    ctx: &SupervisorContext,
    check_hdmi_scdc: bool,
) -> Result<Option<IhubPlanV0300>, NvStatus> {
    let nh = usize::from(state.num_heads).min(GV100_MAX_HEADS);
    let ns = usize::from(state.num_sors).min(GV100_MAX_SORS);
    let nw = usize::from(state.num_windows).min(GV100_MAX_WINDOWS);

    let mut claimed_pads = 0u8;
    let mut claimed_dp_heads = 0u8;
    for s in 0..ns {
        let ac = state.assy_sor_ctrl[s];
        let rc = state.armed_sor_ctrl[s];
        let assy_owners = (ac & 0xff) as u8;
        let armed_owners = (rc & 0xff) as u8;
        let assy_proto = (ac >> 8) & 0xf;
        let armed_proto = (rc >> 8) & 0xf;
        let route = ctx.sor_routes[s];

        if assy_owners == 0 {
            if armed_owners != 0 {
                if usize::from(route.pad_link) >= GV100_MAX_PAD_LINKS {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                if is_dp_protocol(armed_proto)
                    && usize::from(armed_owners.trailing_zeros() as u8)
                        >= usize::from(ARCH_MAX_HEADS)
                {
                    return Err(NV_ERR_INVALID_STATE);
                }
            }
            continue;
        }

        let head = assy_owners.trailing_zeros() as u8;
        if usize::from(head) >= nh {
            return Err(NV_ERR_INVALID_STATE);
        }
        if !is_dp_protocol(assy_proto) && !is_tmds_protocol(assy_proto) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if is_dp_protocol(assy_proto) && assy_owners.count_ones() != 1 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if usize::from(route.pad_link) >= GV100_MAX_PAD_LINKS {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let pad_bit = 1u8 << route.pad_link;
        if (claimed_pads & pad_bit) != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        claimed_pads |= pad_bit;

        let pclk_khz = state.heads[usize::from(head)].assy_pclk_khz();
        if is_dp_protocol(assy_proto) {
            if armed_owners != 0
                && is_dp_protocol(armed_proto)
                && (armed_owners != assy_owners || armed_proto != assy_proto)
            {
                return Err(NvStatus::STATE_IN_USE);
            }
            let head_bit = 1u8 << head;
            if (claimed_dp_heads & head_bit) != 0 {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            claimed_dp_heads |= head_bit;
            if !dp_sst_fits_link_capacity(pclk_khz, 24, route.dp_link_rate, route.dp_lane_count) {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
        } else if is_tmds_protocol(assy_proto)
            && check_hdmi_scdc
            && !route.hdmi_scdc.matches_pixel_clock(pclk_khz)
        {
            return Err(NV_ERR_INVALID_STATE);
        }
    }

    for hs in state.heads.iter().take(nh) {
        if (hs.will_change_vpll() || hs.is_attaching()) && hs.assy_pclk_khz() > 0 {
            let _ = solve_vpll_v0300(hs.assy_pclk_khz(), VPLL_REF_XTAL_KHZ)?;
        }
    }

    let ihub_plan = if ctx.total_ihub_entries > 0 {
        let mut active_win_mask = 0u8;
        for (w, &owner) in state.assy_win_owner.iter().enumerate().take(nw) {
            if owner != WIN_OWNER_NONE as u8 {
                active_win_mask |= 1u8 << w;
            }
        }
        let mut active_curs_mask = 0u8;
        for (h, hs) in state.heads.iter().enumerate().take(nh) {
            if hs.assy_cursor_enabled && hs.assy_sor_mask != 0 {
                active_curs_mask |= 1u8 << h;
            }
        }
        Some(compute_ihub_plan_v0300(
            ctx.total_ihub_entries,
            active_win_mask,
            active_curs_mask,
            state.num_windows,
            state.num_heads,
        )?)
    } else {
        None
    };

    Ok(ihub_plan)
}

/// Handles `SV2` (Heads Blanked): validates all requested SOR protocols, pad-link ownership,
/// DP head uniqueness, DP SST link capacity, HDMI SCDC state, active DP SOR retarget rules,
/// and IHUB mempool capacity upfront before touching hardware; programs VPLL (with
/// `VPLL_CFG2[11]` all-head errata clear), tears down all detaching/replaced SOR routes BEFORE
/// enabling replacements, configures CMGR crossbar + SOR clocks/engines + IHUB pools/watermarks,
/// and restarts supervisor so HW latches ASSY -> ARMED and unblanks heads.
///
/// **DP SOR ownership & retarget contract**:
/// - Every active DP SOR owner mask must select exactly one head (`assy_owners.count_ones() == 1`,
///   unique across DP routes); multi-head DP masks or duplicate DP heads are rejected upfront with
///   `NvStatus::INVALID_ARGUMENT`.
/// - An active DP SOR cannot be retargeted in-place to a different DP head or DP sublink
///   (`armed_owners != assy_owners || armed_proto != assy_proto`) because SV2 does not run DP link
///   training; callers must detach the SOR (`assy_owners == 0`) before re-attaching and retraining
///   it. In-place DP retargets are rejected upfront with `NvStatus::STATE_IN_USE`.
pub fn handle_sv2(
    io: &mut impl RegisterIo,
    state: &SupervisorState,
    ctx: &SupervisorContext,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let nh = usize::from(state.num_heads).min(GV100_MAX_HEADS);
    let ns = usize::from(state.num_sors).min(GV100_MAX_SORS);

    // 0. Upfront pure validation BEFORE writing any clocks, crossbars, or protocol registers.
    let ihub_plan = preflight_sv2_v0300(state, ctx, true)?;

    // 1. Program VPLL for every head with WILL_CHANGE_VPLL or newly attaching.
    for h in 0..nh {
        let hs = &state.heads[h];
        if (hs.will_change_vpll() || hs.is_attaching()) && hs.assy_pclk_khz() > 0 {
            let coeffs = solve_vpll_v0300(hs.assy_pclk_khz(), VPLL_REF_XTAL_KHZ)?;
            program_vpll_v0300(io, h as u8, state.num_heads, coeffs, delay_us)?;
        }
    }

    // 2A. Tear down all detaching or protocol-switching SOR routes FIRST so later DP teardowns
    //     cannot clear `SF_DP_LINKCTL_ENABLE` or crossbar entries belonging to replacement routes.
    for s in 0..ns {
        let ac = state.assy_sor_ctrl[s];
        let rc = state.armed_sor_ctrl[s];
        let assy_owners = (ac & 0xff) as u8;
        let armed_owners = (rc & 0xff) as u8;
        let assy_proto = (ac >> 8) & 0xf;
        let armed_proto = (rc >> 8) & 0xf;
        let route = ctx.sor_routes[s];

        if assy_owners == 0 {
            if armed_owners != 0 {
                let prev_head = armed_owners.trailing_zeros() as u8;
                let sublink = u8::from(armed_proto == SOR_PROTOCOL_DP_B);
                if is_dp_protocol(armed_proto) {
                    sor_dp_teardown_v0300(io, s as u8, sublink, Some(prev_head))?;
                }
                configure_sor_clock(
                    io,
                    s as u8,
                    &SorClkConfig {
                        head: None,
                        pad_link: None,
                        link_speed: 0,
                        mode_bypass: 0,
                        clk_source: 0,
                        div: 0,
                        pll_ref_div: 0,
                        safe_mode: true,
                    },
                )?;
                configure_link_crossbar(io, route.pad_link, None, false)?;
            }
        } else if armed_owners != 0 && is_dp_protocol(armed_proto) && !is_dp_protocol(assy_proto) {
            let prev_head = armed_owners.trailing_zeros() as u8;
            let sublink = u8::from(armed_proto == SOR_PROTOCOL_DP_B);
            sor_dp_teardown_v0300(io, s as u8, sublink, Some(prev_head))?;
        }
    }

    // 2B. Enable all active ASSY SOR routes (crossbar, SOR clock/ctrl, power/PLL, SF DP/HDMI).
    for s in 0..ns {
        let ac = state.assy_sor_ctrl[s];
        let assy_owners = (ac & 0xff) as u8;
        if assy_owners == 0 {
            continue;
        }
        let assy_proto = (ac >> 8) & 0xf;
        let route = ctx.sor_routes[s];
        let head = assy_owners.trailing_zeros() as u8;
        let pclk_khz = state.heads[usize::from(head)].assy_pclk_khz();
        let secondary = assy_proto == SOR_PROTOCOL_DP_B || assy_proto == SOR_PROTOCOL_SINGLE_TMDS_B;

        configure_link_crossbar(io, route.pad_link, Some(s as u8), secondary)?;

        if is_dp_protocol(assy_proto) {
            let sublink = u8::from(assy_proto == SOR_PROTOCOL_DP_B);
            configure_sor_clock(
                io,
                s as u8,
                &SorClkConfig {
                    head: Some(head),
                    pad_link: Some(route.pad_link),
                    link_speed: route.dp_link_rate.code(),
                    mode_bypass: 1, // DP_NORMAL
                    clk_source: 2,  // SINGLE_DPCLK
                    div: 0,
                    pll_ref_div: 0,
                    safe_mode: false,
                },
            )?;
            sor_power_on_v0300(io, s as u8, delay_us)?;
            sor_init_pll_and_wait_lock_v0300(io, s as u8, sublink, delay_us)?;
            sf_dp_configure_v0300(
                io,
                head,
                &SfDpConfig {
                    lane_count: route.dp_lane_count,
                    enhanced_framing: route.enhanced_framing,
                    tu_size: 64,
                    pixel_clock_khz: pclk_khz,
                    link_rate: route.dp_link_rate,
                    bpp: 24,
                },
            )?;
        } else if is_tmds_protocol(assy_proto) {
            let speed = if pclk_khz > 340_000 {
                DpLinkRate::Hbr2.code()
            } else {
                DpLinkRate::Hbr.code()
            };
            configure_sor_clock(
                io,
                s as u8,
                &SorClkConfig {
                    head: Some(head),
                    pad_link: Some(route.pad_link),
                    link_speed: speed,
                    mode_bypass: 0, // NONE
                    clk_source: 0,  // SINGLE_PCLK
                    div: 0,
                    pll_ref_div: 0,
                    safe_mode: false,
                },
            )?;
            sor_power_on_v0300(io, s as u8, delay_us)?;
            sor_init_pll_and_wait_lock_v0300(io, s as u8, 0, delay_us)?;
            configure_hdmi_v0300(
                io,
                head,
                s as u8,
                pclk_khz,
                route.enable_hdmi_audio,
                route.hdmi_scdc,
            )?;
        }
    }

    // 3. Program pre-validated IHUB pools, fetch meters, req limits, hidden watermarks, and latch.
    if let Some(ref plan) = ihub_plan {
        program_ihub_v0300(io, plan, delay_us)?;
    }

    restart_supervisor(io, delay_us)
}

/// Handles `SV3` (Post-Modeset, scanout live): unmutes DP via `SF_DP_FLUSH` (`0x616554`),
/// re-enables RG underflow reporting on active heads, and restarts supervisor so Core
/// transitions back to `IDLE (0xB)`.
pub fn handle_sv3(
    io: &mut impl RegisterIo,
    state: &SupervisorState,
    _ctx: &SupervisorContext,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let nh = usize::from(state.num_heads).min(GV100_MAX_HEADS);
    let mut enable_underflow = 0u32;
    for (h, hs) in state.heads.iter().enumerate().take(nh) {
        if hs.assy_sor_mask != 0 {
            if is_dp_protocol(u32::from(hs.assy_sor_protocol)) {
                sf_dp_flush_v0300(io, h as u8, false, false, delay_us)?;
            }
            enable_underflow |= 1u32 << h;
        }
    }
    if enable_underflow != 0 {
        io.write32(NV_PDISP_FE_EVT_STAT_ERROR_DISP, enable_underflow)?;
        io.write32(NV_PDISP_FE_EVT_EN_SET_ERROR_DISP, enable_underflow)?;
    }
    restart_supervisor(io, delay_us)
}

// ============================================================================
// Unit Tests (comprehensive mock-RegisterIo verification of every [BIN-580] & [HIDDEN-580] path)
// ============================================================================

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::dp_aux::{
        DP_AUX_ADDR, DP_AUX_CTRL, DP_AUX_CTRL_CMDLEN_MASK, DP_AUX_CTRL_CMD_AUXRD,
        DP_AUX_CTRL_CMD_AUXWR, DP_AUX_CTRL_TRANSACTREQ, DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS,
    };
    use crate::gpu::test_mmio::MockBar0;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    /// Shared DP AUX + SOR mock for DP 1.4 link-training tests (normal CR/EQ, short EQ
    /// reply rejection, and exit-pattern error handling), backed by `MockBar0` for SOR regs.
    struct MockDpTrainIo {
        base_aux: u32,
        bar0: MockBar0,
        dpcd: BTreeMap<u32, u8>,
        dpcd_rev: u8,
        rd_interval: u8,
        aux_data_out: [u32; 4],
        aux_data_in: [u32; 4],
        aux_addr: u32,
        aux_stat: u32,
        cr_reads: u32,
        eq_reads: u32,
        clk_sor_rate_before_link_bw: Option<u32>,
        short_eq_reply: bool,
        never_lock_cr: bool,
        fail_src_none: bool,
        fail_sink_none: bool,
        aux_100_stat_override: Option<u32>,
        dpcd_102_writes: Vec<u8>,
    }

    impl MockDpTrainIo {
        fn new(port: u8) -> Self {
            let mut bar0 = MockBar0::new();
            bar0.set(NV_PDISP_SOR_DP_PLL_STATUS_BASE, SOR_DP_PLL_STATUS_LOCK);
            Self {
                base_aux: DpAuxArch::Volta.port_base(port).unwrap(),
                bar0,
                dpcd: BTreeMap::new(),
                dpcd_rev: 0x14,
                rd_interval: 0x00,
                aux_data_out: [0; 4],
                aux_data_in: [0; 4],
                aux_addr: 0,
                aux_stat: DP_AUX_STAT_HPD_STATUS,
                cr_reads: 0,
                eq_reads: 0,
                clk_sor_rate_before_link_bw: None,
                short_eq_reply: false,
                never_lock_cr: false,
                fail_src_none: false,
                fail_sink_none: false,
                aux_100_stat_override: None,
                dpcd_102_writes: Vec::new(),
            }
        }
    }

    impl RegisterIo for MockDpTrainIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset >= self.base_aux && offset < self.base_aux + 0x50 {
                let rel = offset - self.base_aux;
                return match rel {
                    0x10..=0x1c => Ok(self.aux_data_in[((rel - 0x10) / 4) as usize]),
                    x if x == DP_AUX_CTRL => Ok(0),
                    x if x == DP_AUX_STAT => Ok(self.aux_stat),
                    _ => Ok(0),
                };
            }
            self.bar0.rd32(offset)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_src_none && offset == NV_PDISP_SOR_DP_TPG_BASE && value == 0x5050_5050 {
                return Err(NV_ERR_TIMEOUT);
            }
            if offset >= self.base_aux && offset < self.base_aux + 0x50 {
                let rel = offset - self.base_aux;
                match rel {
                    0x00..=0x0c => self.aux_data_out[(rel / 4) as usize] = value,
                    x if x == DP_AUX_ADDR => self.aux_addr = value,
                    x if x == DP_AUX_CTRL && (value & DP_AUX_CTRL_TRANSACTREQ) != 0 => {
                        let cmd = value & (0xf << 12);
                        let len = ((value & DP_AUX_CTRL_CMDLEN_MASK) + 1) as usize;
                        if cmd == DP_AUX_CTRL_CMD_AUXWR {
                            if self.aux_addr == 0x00100 {
                                self.clk_sor_rate_before_link_bw = self
                                    .bar0
                                    .regs
                                    .get(&NV_PDISP_FE_CMGR_CLK_SOR_BASE)
                                    .map(|&v| (v >> 18) & 0x1f);
                                if let Some(st) = self.aux_100_stat_override {
                                    self.aux_stat = st;
                                    return Ok(());
                                }
                            }
                            if self.aux_addr == 0x00102 {
                                let b0 = (self.aux_data_out[0] & 0xff) as u8;
                                self.dpcd_102_writes.push(b0);
                                if self.fail_sink_none && b0 == 0 {
                                    self.aux_stat = DP_AUX_STAT_HPD_STATUS | 0x100; // TIMEOUT bit 8
                                    return Ok(());
                                }
                            }
                            for i in 0..len {
                                let b = ((self.aux_data_out[i / 4] >> ((i % 4) * 8)) & 0xff) as u8;
                                self.dpcd.insert(self.aux_addr + i as u32, b);
                            }
                            self.aux_stat = DP_AUX_STAT_HPD_STATUS | (len as u32);
                        } else if cmd == DP_AUX_CTRL_CMD_AUXRD {
                            let pat = self.dpcd.get(&0x00102).copied().unwrap_or(0);
                            let mut resp = [0u8; 16];
                            let mut reply_len = len;
                            if self.aux_addr == 0x00000 {
                                resp[0] = self.dpcd_rev;
                                resp[0x0e] = self.rd_interval;
                            } else if self.aux_addr == 0x00202 && !self.never_lock_cr {
                                if self.short_eq_reply {
                                    if pat == 0x21 {
                                        // CR returns full 6 bytes with stale align=1 in byte 2.
                                        resp[0] = 0x11;
                                        resp[1] = 0x11;
                                        resp[2] = 0x01;
                                    } else {
                                        // EQ returns short 3-byte reply [0x77, 0x77, 0x01] -> MUST fail!
                                        resp[0] = 0x77;
                                        resp[1] = 0x77;
                                        resp[2] = 0x01;
                                        reply_len = 3;
                                    }
                                } else if pat == 0x21 {
                                    self.cr_reads += 1;
                                    if self.cr_reads == 1 {
                                        // Ask for swing=1, preemph=1 on all 4 lanes
                                        resp[4] = 0x55;
                                        resp[5] = 0x55;
                                    } else {
                                        resp[0] = 0x11;
                                        resp[1] = 0x11;
                                    }
                                } else {
                                    self.eq_reads += 1;
                                    if self.eq_reads == 1 {
                                        resp[0] = 0x11;
                                        resp[1] = 0x11;
                                        // Nibble 0xA asks for swing=2, preemph=2 (sum 4 > 3);
                                        // must normalize to valid boundary pair (swing=1, pre=2).
                                        resp[4] = 0xaa;
                                        resp[5] = 0xaa;
                                    } else {
                                        resp[0] = 0x77;
                                        resp[1] = 0x77;
                                        resp[2] = 0x01; // INTERLANE_ALIGN_DONE
                                    }
                                }
                            }
                            self.aux_data_in = [0; 4];
                            for (i, &byte) in resp.iter().enumerate().take(reply_len) {
                                self.aux_data_in[i / 4] |= u32::from(byte) << ((i % 4) * 8);
                            }
                            self.aux_stat = DP_AUX_STAT_HPD_STATUS | (reply_len as u32);
                        }
                    }
                    _ => {}
                }
                return Ok(());
            }
            let stored =
                if offset == NV_PDISP_SOR_PWR_BASE || offset == NV_PDISP_SOR_LANE_SEQ_CTL_BASE {
                    value & !(1 << 31)
                } else {
                    value
                };
            self.bar0.wr32(offset, stored)
        }
    }

    struct MockV0300Io {
        regs: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        /// Optional auto-transition on CHNCTL write: if true, ALLOC -> IDLE, 0 -> DEALLOC.
        auto_channel_fsm: bool,
        /// If true, keep channel BUSY until TRASH_AND_ABORT is written.
        wedge_channel_until_abort: bool,
        aborted: bool,
    }

    impl MockV0300Io {
        fn new() -> Self {
            Self {
                regs: BTreeMap::new(),
                writes: Vec::new(),
                auto_channel_fsm: true,
                wedge_channel_until_abort: false,
                aborted: false,
            }
        }
        fn set(&mut self, reg: u32, val: u32) {
            self.regs.insert(reg, val);
        }
        fn get(&self, reg: u32) -> u32 {
            self.regs.get(&reg).copied().unwrap_or(0)
        }
    }

    impl RegisterIo for MockV0300Io {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            // Strictly forbid touching GA102+ 0x611868 SEM_WIN on GV100 v03_00!
            assert_ne!(offset, 0x0061_1868, "v03_00 must never read GA102+ SEM_WIN");
            Ok(self.get(offset))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            assert_ne!(
                offset, 0x0061_1868,
                "v03_00 must never write GA102+ SEM_WIN"
            );
            self.writes.push((offset, value));

            // Self-clearing trigger bits on hardware registers:
            if offset == NV_PDISP_FE_SUPERVISOR_MAIN {
                self.regs.insert(offset, value & !SUPERVISOR_MAIN_RESTART);
                return Ok(());
            }
            if offset == NV_PDISP_IHUB_COMMON_CONFIG_CONTROL {
                self.regs
                    .insert(offset, value & !IHUB_CONFIG_CONTROL_UPDATE);
                return Ok(());
            }
            // SF_DP_FLUSH trigger bit 2 self-clears
            if offset >= NV_PDISP_SF_DP_FLUSH_BASE
                && (offset - NV_PDISP_SF_DP_FLUSH_BASE).is_multiple_of(NV_PDISP_HEAD_STRIDE)
                && (offset - NV_PDISP_SF_DP_FLUSH_BASE) / NV_PDISP_HEAD_STRIDE < 8
            {
                self.regs.insert(offset, value & !SF_DP_FLUSH_CNTL_TRIGGER);
                return Ok(());
            }
            // SOR_PWR bit 31 self-clears
            if offset >= NV_PDISP_SOR_PWR_BASE
                && (offset - NV_PDISP_SOR_PWR_BASE).is_multiple_of(NV_PDISP_SOR_STRIDE)
                && (offset - NV_PDISP_SOR_PWR_BASE) / NV_PDISP_SOR_STRIDE < 8
            {
                self.regs.insert(offset, value & !SOR_PWR_SETTING_NEW);
                return Ok(());
            }
            // SOR_LANE_SEQ_CTL bit 31 self-clears
            if offset >= NV_PDISP_SOR_LANE_SEQ_CTL_BASE
                && (offset - NV_PDISP_SOR_LANE_SEQ_CTL_BASE).is_multiple_of(NV_PDISP_SOR_STRIDE)
                && (offset - NV_PDISP_SOR_LANE_SEQ_CTL_BASE) / NV_PDISP_SOR_STRIDE < 8
            {
                self.regs
                    .insert(offset, value & !SOR_LANE_SEQ_CTL_SETTING_NEW);
                return Ok(());
            }
            // VPLL_CFG enable automatically locks bit 17
            if offset >= NV_PDISP_VPLL_CFG_BASE
                && (offset - NV_PDISP_VPLL_CFG_BASE).is_multiple_of(NV_PDISP_HEAD_STRIDE)
                && (offset - NV_PDISP_VPLL_CFG_BASE) / NV_PDISP_HEAD_STRIDE < 4
            {
                let v = if (value & VPLL_CFG_ENABLE) != 0 {
                    value | VPLL_CFG_PLL_LOCK
                } else {
                    value & !VPLL_CFG_PLL_LOCK
                };
                self.regs.insert(offset, v);
                return Ok(());
            }
            // EXCEPT restart trigger bit 31 self-clears
            if (NV_PDISP_FE_EXCEPT_BASE
                ..NV_PDISP_FE_EXCEPT_BASE + (MAX_EXCEPT_CHANNEL_INDEX + 1) * 12)
                .contains(&offset)
                && (offset - NV_PDISP_FE_EXCEPT_BASE).is_multiple_of(12)
            {
                self.regs.insert(offset, value & !EXCEPT_RESTART_TRIGGER);
                return Ok(());
            }
            // W1C EVT_STAT registers (`0x611800..0x611864`) and PMGR AUX (`0xDC60`)
            if (NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE..=NV_PDISP_FE_EVT_STAT_OR).contains(&offset)
                || offset == NV_PMGR_RM_INTR_AUX
            {
                let cur = self.get(offset);
                self.regs.insert(offset, cur & !value);
                return Ok(());
            }
            // CHNCTL FSM simulation
            if self.auto_channel_fsm {
                if offset == NV_PDISP_FE_CHNCTL_CORE {
                    self.regs.insert(offset, value);
                    if (value & CHNCTL_TRASH_AND_ABORT) != 0 {
                        self.aborted = true;
                    }
                    let next_state = if value == 0 {
                        CHNSTATUS_STATE_DEALLOC
                    } else if (value & CHNCTL_ALLOCATION) != 0 {
                        CHNSTATUS_CORE_STATE_IDLE
                    } else {
                        self.get(NV_PDISP_FE_CHNSTATUS_CORE) >> 16
                    };
                    self.regs
                        .insert(NV_PDISP_FE_CHNSTATUS_CORE, next_state << 16);
                    return Ok(());
                }
                if (NV_PDISP_FE_CHNCTL_WIN_BASE..NV_PDISP_FE_CHNCTL_WIN_BASE + 32 * 4)
                    .contains(&offset)
                {
                    let w = (offset - NV_PDISP_FE_CHNCTL_WIN_BASE) / 4;
                    self.regs.insert(offset, value);
                    if (value & CHNCTL_TRASH_AND_ABORT) != 0 {
                        self.aborted = true;
                    }
                    let st_reg = NV_PDISP_FE_CHNSTATUS_WIN_BASE + w * 4;
                    if value == 0 {
                        self.regs.insert(st_reg, CHNSTATUS_STATE_DEALLOC << 16);
                    } else if !self.wedge_channel_until_abort || self.aborted {
                        self.regs.insert(st_reg, CHNSTATUS_NONCORE_STATE_IDLE << 16);
                    }
                    return Ok(());
                }
                if (NV_PDISP_FE_CHNCTL_CURS_BASE..NV_PDISP_FE_CHNCTL_CURS_BASE + 8 * 4)
                    .contains(&offset)
                {
                    let h = (offset - NV_PDISP_FE_CHNCTL_CURS_BASE) / 4;
                    self.regs.insert(offset, value);
                    let st_reg = NV_PDISP_FE_CHNSTATUS_CURS_BASE + h * 4;
                    let next = if value == 0 {
                        CHNSTATUS_STATE_DEALLOC
                    } else {
                        CHNSTATUS_NONCORE_STATE_IDLE
                    };
                    self.regs.insert(st_reg, next << 16);
                    return Ok(());
                }
            }

            self.regs.insert(offset, value);
            Ok(())
        }
    }

    #[test]
    fn disp_state_load_mirrors_sw_caps_decodes_hidden_ihub_width_and_locks() {
        let mut io = MockV0300Io::new();
        io.set(NV_PDISP_FE_HW_SYS_CAP, 0x0000_0f0f); // 4 heads (0..3), 4 SORs (0..3)
        io.set(NV_PDISP_FE_HW_SYS_CAPB, 0x0000_00ff); // 8 windows (0..7)
        io.set(NV_PDISP_FE_MISC_CONFIGA, (8 << 20) | (4 << 8) | 4);
        // [HIDDEN-580]: ENTRY_WIDTH in [31:30] = 2 -> 32 << 2 = 128 B! Put decoy bits in [17:16] = 3!
        io.set(
            NV_PDISP_IHUB_COMMON_CAPA,
            (2u32 << 30) | (1 << 21) | (1 << 18) | (3 << 16) | 0x0500,
        );
        io.set(NV_PDISP_IHUB_COMMON_CAPA + 4, 0x1111_2222);
        io.set(NV_PDISP_IHUB_COMMON_CAPA + 8, 0x3333_4444);
        io.set(NV_PDISP_IHUB_COMMON_CAPA + 12, 0x5555_6666);
        io.set(NV_PDISP_IHUB_COMMON_CAPE, 0x7777_8888);
        io.set(NV_PDISP_IHUB_COMMON_CAPF, 0x9999_aaaa);
        io.set(NV_PDISP_SOR_CAP_BASE, 0x0102_0304);
        io.set(NV_PDISP_SOR_CAP_BASE + NV_PDISP_SOR_STRIDE, 0x0506_0708);
        io.set(NV_PDISP_RG_HEAD_CLK_CAP_BASE, 0x0000_0085);

        let caps =
            disp_state_load_v0300(&mut io, 0x0000_0001_0001_0000, InstMemTarget::PhysNvm).unwrap();

        assert_eq!(caps.head_mask, 0x0f);
        assert_eq!(caps.sor_mask, 0x0f);
        assert_eq!(caps.window_mask, 0x0000_00ff);
        assert_eq!(caps.ihub_mempool_entries, 0x0500);
        // Verified [31:30] -> 128 B (NOT [17:16] -> 256 B!)
        assert_eq!(caps.ihub_entry_width_bytes, 128);
        assert_eq!(caps.ihub_feature_caps, 0x0024_0000);

        // Verify instmem programmed, SW caps mirrored, and FE_LOCK_CAPS[0] locked!
        assert_eq!(io.get(nvdisp_instmem::NV_PDISP_FE_INST_MEM0), 0x9);
        assert_eq!(io.get(nvdisp_instmem::NV_PDISP_FE_INST_MEM1), 0x0001_0001);
        assert_eq!(io.get(NV_PDISP_FE_SW_SYS_CAP), 0x0000_0f0f);
        assert_eq!(io.get(NV_PDISP_FE_SW_SYS_CAPB), 0x0000_00ff);
        assert_eq!(io.get(NV_PDISP_FE_SW_IHUB_COMMON_CAPA + 4), 0x1111_2222);
        assert_eq!(io.get(NV_PDISP_FE_SW_IHUB_COMMON_CAPE), 0x7777_8888);
        assert_eq!(io.get(NV_PDISP_FE_SW_IHUB_COMMON_CAPF), 0x9999_aaaa);
        assert_eq!(io.get(NV_PDISP_FE_SW_SOR_CAP_BASE), 0x0102_0304);
        assert_eq!(io.get(NV_PDISP_FE_SW_SOR_CAP_BASE + 8), 0x0506_0708);
        assert_eq!(io.get(NV_PDISP_FE_SW_HEAD_CLK_CAP_BASE), 0x85);
        assert_eq!(io.get(NV_PDISP_FE_SW_HEAD_CLK_CAP_BASE + 4), 0x85); // fallback default
        assert_eq!(io.get(NV_PDISP_FE_SW_SOR_CLK_CAP_BASE), 0x003c_0036);
        assert_eq!(io.get(NV_PDISP_FE_LOCK_CAPS), FE_LOCK_CAPS_LOCKED);

        disp_state_unload_v0300(&mut io, 4).unwrap();
        assert_eq!(io.get(nvdisp_instmem::NV_PDISP_FE_INST_MEM0), 0x0);
    }

    #[test]
    fn channel_lifecycle_uefi_takeover_exception_and_trash_abort_fallback() {
        let mut io = MockV0300Io::new();
        // Start Core in EFI_OPER (state 7) to exercise UEFI takeover!
        io.set(NV_PDISP_FE_CHNSTATUS_CORE, 7 << 16);

        let core_cfg = DmaChannelAllocConfig {
            channel: DispChannelId::Core,
            pb_pa: 0x0000_0100_0020_0000, // 40-bit+ PA
            pb_target: InstMemTarget::PhysNvm,
            client_id: 0x1234,
            subdev_mask: 1,
            intr_during_shutdown: false,
        };
        alloc_dma_channel(&mut io, &core_cfg, &mut |_| {}).unwrap();
        // Verify PBBASE, PBBASEHI, PBSUBDEV, PBCLIENT and CHNCTL=0x13
        assert_eq!(
            io.get(NV_PDISP_FE_PBBASE_BASE),
            (((0x0000_0100_0020_0000u64 >> 12) << 4) as u32) | 1
        );
        assert_eq!(io.get(NV_PDISP_FE_PBBASEHI_BASE), 1);
        assert_eq!(io.get(NV_PDISP_FE_PBSUBDEV_BASE), 1);
        assert_eq!(io.get(NV_PDISP_FE_PBCLIENT_BASE), 0x1234);
        assert_eq!(io.get(NV_PDISP_FE_CHNCTL_CORE), 0x13);
        assert!(is_channel_idle(&mut io, DispChannelId::Core, 0, 0).unwrap());

        // Allocate CursorImm(1) and check PIO free slots mask (& 0x3F)
        alloc_cursor_channel(&mut io, 1, &mut |_| {}).unwrap();
        assert_eq!(io.get(NV_PDISP_FE_CHNCTL_CURS_BASE + 4), 1);
        io.set(0x006d_9008, 0xffff_ff04); // FREE = 4 in [5:0]
        assert!(is_channel_idle(&mut io, DispChannelId::CursorImm(1), 0, 2).unwrap());

        // Clear channel exception on Core (chn=0 -> 0x611020)
        io.set(NV_PDISP_FE_EXCEPT_BASE, (5 << 12) | 0x0200);
        io.set(NV_PDISP_FE_EXCEPTARG_BASE, 0xdead_beef);
        io.set(NV_PDISP_FE_EXCEPTERR_BASE, 0x0000_0042);
        io.set(NV_PDISP_FE_EVT_STAT_EXC_OTHER, 1);
        let exc = clear_channel_exception(&mut io, DispChannelId::Core, &mut |_| {}).unwrap();
        assert_eq!(exc.method_offset, 0x0200);
        assert_eq!(exc.reason, 5);
        assert_eq!(exc.arg, 0xdead_beef);
        assert_eq!(exc.err_code, 0x42);
        assert_eq!(io.get(NV_PDISP_FE_EVT_STAT_EXC_OTHER), 0);
        assert!(io
            .writes
            .contains(&(NV_PDISP_FE_EXCEPT_BASE, EXCEPT_RESTART_SKIP_TRIGGER)));

        // Wedged Window(0) triggers TRASH_AND_ABORT (0x4810) fallback on free!
        io.wedge_channel_until_abort = true;
        io.set(NV_PDISP_FE_CHNSTATUS_WIN_BASE, 5 << 16); // BUSY
        free_channel(&mut io, DispChannelId::Window(0), &mut |_| {}).unwrap();
        assert!(io.aborted);
        assert!(io.writes.contains(&(
            NV_PDISP_FE_CHNCTL_WIN_BASE,
            CHNCTL_TRASH_ABORT_PUT | CHNCTL_IGNORE_INTERLOCK
        )));
        assert_eq!(io.get(NV_PDISP_FE_CHNSTATUS_WIN_BASE), 0);
    }

    #[test]
    fn pdisp_and_pmgr_irqs_ack_cleanly_without_touching_ga102_sem_win() {
        let mut io = MockV0300Io::new();
        enable_head_vblank(&mut io, 0).unwrap();
        assert_eq!(
            io.get(NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE),
            HEAD_TIMING_LAST_DATA_BIT
        );
        enable_supervisor_and_exception_irqs(&mut io, 0xff, 0x0f).unwrap();
        assert_eq!(io.get(NV_PDISP_FE_RM_INTR_EN_CTRL_DISP), 0x187);
        assert!(io
            .writes
            .contains(&(NV_PMC_INTR_EN_SET_0, NV_PMC_INTR_PDISP)));

        // Simulate head 0 LAST_DATA + SV2 + ERROR_DISP + EXC_WIN(1)
        io.set(
            NV_PDISP_FE_RM_INTR_DISPATCH,
            (1 << 0) | RM_INTR_DISPATCH_EXC_WIN | RM_INTR_DISPATCH_CTRL_DISP,
        );
        io.set(
            NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING_BASE,
            HEAD_TIMING_LAST_DATA_BIT,
        );
        io.set(
            NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE,
            HEAD_TIMING_LAST_DATA_BIT,
        );
        io.set(NV_PDISP_FE_RM_INTR_STAT_EXC_WIN, 0x02);
        io.set(NV_PDISP_FE_EVT_STAT_EXC_WIN, 0x02);
        io.set(
            NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP,
            CTRL_DISP_SV2 | CTRL_DISP_ERROR,
        );
        io.set(NV_PDISP_FE_EVT_STAT_CTRL_DISP, CTRL_DISP_SV2);
        io.set(NV_PDISP_FE_EVT_STAT_ERROR_DISP, 0x1_0001);
        io.set(NV_PDISP_HEAD_ERR_STAT_BASE, 0x04);
        io.set(NV_PDISP_FE_ERR_ADDR, 0x0068_200c);

        let st = read_and_ack_pdisp_intr(&mut io, 4).unwrap();
        assert_eq!(st.vblank_head_mask, 0x1);
        assert_eq!(st.sv_mask, CTRL_DISP_SV2 as u8);
        assert_eq!(st.exc_win, 0x02);
        assert_eq!(st.error_disp, 0x1_0001);
        assert_eq!(st.head_errors[0], 0x04);
        assert_eq!(st.fe_err_addr, 0x0068_200c);
        assert_eq!(io.get(NV_PDISP_FE_EVT_STAT_CTRL_DISP), 0);
        assert_eq!(io.get(NV_PDISP_FE_EVT_STAT_ERROR_DISP), 0);

        // PMGR AUX interrupts (`0xDC60`/`0xDC68`, PMC bit 21)
        enable_pmgr_aux_intr(&mut io, 0b0011).unwrap();
        assert_eq!(io.get(NV_PMGR_RM_INTR_EN_AUX), 0x0000_0077);
        assert!(io
            .writes
            .contains(&(NV_PMC_INTR_EN_SET_0, NV_PMC_INTR_PMGR)));
        io.set(NV_PMGR_RM_INTR_AUX, (1 << 0) | (1 << 6)); // port 0 PLUG, port 1 IRQ
        let aux = read_and_ack_pmgr_aux_intr(&mut io).unwrap();
        assert_eq!(aux.plug_mask, 0b0001);
        assert_eq!(aux.irq_mask, 0b0010);
        assert_eq!(io.get(NV_PMGR_RM_INTR_AUX), 0);
    }

    #[test]
    fn vpll_solver_and_hidden_cfg2_bit11_all_head_errata_clear() {
        // Exact integer modes: 1080p60 (148.5 MHz), 4K60 (594 MHz)
        let c1080 = solve_vpll_v0300(148_500, VPLL_REF_XTAL_KHZ).unwrap();
        assert!(!c1080.en_sdm);
        assert_eq!(c1080.actual_khz(VPLL_REF_XTAL_KHZ), 148_500);

        let c4k = solve_vpll_v0300(594_000, VPLL_REF_XTAL_KHZ).unwrap();
        assert!(!c4k.en_sdm);
        assert_eq!(c4k.actual_khz(VPLL_REF_XTAL_KHZ), 594_000);

        // Fractional mode: 640x480@59.94Hz (25.175 MHz)
        let cvga = solve_vpll_v0300(25_175, VPLL_REF_XTAL_KHZ).unwrap();
        assert!(cvga.en_sdm);
        assert!(cvga.actual_khz(VPLL_REF_XTAL_KHZ).abs_diff(25_175) <= 1);

        // Program head 1 with errata bit 11 set on ALL 4 heads -> ALL 4 heads must clear bit 11!
        let mut io = MockV0300Io::new();
        for h in 0..4u32 {
            io.set(
                NV_PDISP_VPLL_CFG2_BASE + h * NV_PDISP_HEAD_STRIDE,
                VPLL_CFG2_ERRATA_BIT11 | 0x5,
            );
        }
        program_vpll_v0300(&mut io, 1, 4, c1080, &mut |_| {}).unwrap();
        for h in 0..4u32 {
            let v = io.get(NV_PDISP_VPLL_CFG2_BASE + h * NV_PDISP_HEAD_STRIDE);
            assert_eq!(
                v & VPLL_CFG2_ERRATA_BIT11,
                0,
                "head {h} CFG2[11] must be cleared"
            );
        }
        // Verify RG switched to SAFE before VPLL and back to NORMAL after VPLL
        let rg1 = NV_PDISP_FE_CMGR_CLK_RG_BASE + NV_PDISP_HEAD_STRIDE;
        let rg_writes: Vec<u32> = io
            .writes
            .iter()
            .filter(|(r, _)| *r == rg1)
            .map(|(_, v)| *v)
            .collect();
        assert_eq!(
            rg_writes,
            std::vec![CMGR_CLK_RG_MODE_SAFE, CMGR_CLK_RG_MODE_NORMAL]
        );
        assert_eq!(
            io.get(NV_PDISP_VCLK_OUT_BASE + NV_PDISP_HEAD_STRIDE)
                & (VCLK_OUT_ENABLE | VCLK_OUT_VPLL_SEL),
            VCLK_OUT_ENABLE | VCLK_OUT_VPLL_SEL
        );
    }

    #[test]
    fn ihub_hidden_watermarks_and_sor_lane_swap_match_bin580() {
        let mut io = MockV0300Io::new();
        // 1024 entries, 2 active windows (0, 2), 1 active cursor (head 0 = 16 entries -> 504/win)
        let plan = compute_ihub_plan_v0300(1024, 0b0101, 0b0001, 4, 2).unwrap();
        assert_eq!(plan.curs_entries[0], 16);
        assert_eq!(plan.win_entries[0], 504);
        assert_eq!(plan.win_entries[2], 504);
        assert_eq!(plan.win_entries[1], 0);

        program_ihub_v0300(&mut io, &plan, &mut |_| {}).unwrap();
        let expected_wm = (504u32 * 0x2a80).div_ceil(400) & 0x1fff_ffff;
        assert_eq!(io.get(NV_PDISP_IHUB_WINDOW_CRIT_WM_CTL_BASE), 0x6000_0000);
        assert_eq!(io.get(NV_PDISP_IHUB_WINDOW_CRIT_WM_BASE), expected_wm);
        // Inactive window 1 gets 0x1FFF_FFFF!
        assert_eq!(
            io.get(NV_PDISP_IHUB_WINDOW_CRIT_WM_BASE + NV_PDISP_IHUB_STRIDE),
            0x1fff_ffff
        );
        // Active cursor 0 gets 0x6000_0000 + computed watermark; inactive cursor 1 gets 0x1FFF_FFFF
        assert_eq!(io.get(NV_PDISP_IHUB_CURS_CRIT_WM_CTL_BASE), 0x6000_0000);
        assert_eq!(
            io.get(NV_PDISP_IHUB_CURS_CRIT_WM_BASE + NV_PDISP_IHUB_STRIDE),
            0x1fff_ffff
        );
        assert!(io.writes.contains(&(
            NV_PDISP_IHUB_COMMON_CONFIG_CONTROL,
            IHUB_CONFIG_CONTROL_UPDATE
        )));

        // Exact `_nv056981rm` lane 0 <-> lane 2 swap (lanes 1 & 3 stay fixed!)
        let lanes = [0x11, 0x22, 0x33, 0x44];
        assert_eq!(pack_dp_lane_bytes(lanes, false), 0x4433_2211);
        assert_eq!(pack_dp_lane_bytes(lanes, true), 0x4411_2233);
        assert_eq!(unpack_dp_lane_bytes(0x4411_2233, true), lanes);
    }

    #[test]
    fn dp_link_training_cr_and_eq_with_lane_swap_and_adjust_requests() {
        let mut io = MockDpTrainIo::new(0);
        io.rd_interval = 0x01; // DP 1.4: CR stays 100 us, EQ waits 4_000 us (4 ms)!
                               // Pre-seed FE_CMGR_CLK_SOR at HBR2 (0x14) with DP_NORMAL | SINGLE_DPCLK to verify
                               // train_dp_link_v0300 updates source link rate to HBR3 (0x1E) before training sink!
        io.bar0.set(
            NV_PDISP_FE_CMGR_CLK_SOR_BASE,
            (u32::from(DpLinkRate::Hbr2.code()) << 18) | (1 << 16) | (2 << 24) | 0x40,
        );

        let params = DpTrainParams {
            aux_arch: DpAuxArch::Volta,
            aux_port: 0,
            sor: 0,
            sublink: 0,
            is_lane_swapped: true,
            link_rate: DpLinkRate::Hbr3,
            lane_count: 4,
            enhanced_framing: true,
            tps3_supported: true,
            tps4_supported: true,
        };
        let mut delays = Vec::new();
        let res = train_dp_link_v0300(&mut io, &params, &mut |us| delays.push(us)).unwrap();
        assert_eq!(res.eq_pattern, DpTrainingPattern::Tps4);
        assert_eq!(res.cr_iterations, 2);
        assert_eq!(res.eq_iterations, 2);
        // Normalized boundary pair: swing + preemph == 3 (1 + 2 = 3).
        assert_eq!(res.swing, [1, 1, 1, 1]);
        assert_eq!(res.preemph, [2, 2, 2, 2]);
        // DPCD TRAINING_LANEn_SET (0x103..=0x106): swing=1 | MAX_SWING(0x04) | (pre=2 << 3) | MAX_PRE(0x20) = 0x35.
        for lane in 0..4u32 {
            assert_eq!(io.dpcd.get(&(0x00103 + lane)).copied(), Some(0x35));
        }
        // Source CMGR link speed updated to HBR3 (0x1E) BEFORE sink LINK_BW_SET write, preserving other fields.
        assert_eq!(
            io.clk_sor_rate_before_link_bw,
            Some(u32::from(DpLinkRate::Hbr3.code()))
        );
        assert_eq!(
            io.bar0.get(NV_PDISP_FE_CMGR_CLK_SOR_BASE),
            (u32::from(DpLinkRate::Hbr3.code()) << 18) | (1 << 16) | (2 << 24) | 0x40
        );
        // DP 1.4 with TRAINING_AUX_RD_INTERVAL=1: 2 CR waits of 100 us + 2 EQ waits of 4_000 us.
        assert_eq!(delays.iter().filter(|&&d| d == 100).count(), 2);
        assert_eq!(delays.iter().filter(|&&d| d == 4_000).count(), 2);
        // Final DPCD 0x102 must be 0x00 (normal video) and SOR_PLL0 programmed to 0x05050300!
        assert_eq!(io.dpcd.get(&0x00102).copied(), Some(0x00));
        assert_eq!(io.bar0.get(NV_PDISP_SOR_PLL0_BASE), SOR_PLL0_DEFAULT_BITS);
        assert_eq!(io.bar0.get(NV_PDISP_SOR_SEQ_INST0_BASE), SOR_SEQ_INST0_VAL);
        assert_eq!(io.bar0.get(NV_PDISP_SOR_SEQ_INST8_BASE), SOR_SEQ_INST8_VAL);

        // DP 1.2 (rev 0x12) with TRAINING_AUX_RD_INTERVAL=1 waits 4_000 us for BOTH CR and EQ!
        io.dpcd_rev = 0x12;
        io.rd_interval = 0x01;
        io.cr_reads = 0;
        io.eq_reads = 0;
        let mut delays_12 = Vec::new();
        train_dp_link_v0300(&mut io, &params, &mut |us| delays_12.push(us)).unwrap();
        assert_eq!(delays_12.iter().filter(|&&d| d == 4_000).count(), 4);
        assert_eq!(delays_12.iter().filter(|&&d| d == 100).count(), 0);

        // DP 1.2 (rev 0x12) with TRAINING_AUX_RD_INTERVAL=0 retains 100 us CR & 400 us EQ defaults!
        io.rd_interval = 0x00;
        io.cr_reads = 0;
        io.eq_reads = 0;
        let mut delays_default = Vec::new();
        train_dp_link_v0300(&mut io, &params, &mut |us| delays_default.push(us)).unwrap();
        assert_eq!(delays_default.iter().filter(|&&d| d == 100).count(), 2);
        assert_eq!(delays_default.iter().filter(|&&d| d == 400).count(), 2);
    }

    #[test]
    fn supervisor_sv1_sv2_sv3_full_modeset_cycle_programs_all_subsystems() {
        let mut io = MockV0300Io::new();
        // Configure Core ASSY for Head 0 -> SOR 1 (DP_A, 1080p60 148.5 MHz, Window 0 + Cursor 0)
        io.set(NV_PDISP_FE_SUPERVISOR_MAIN, SUPERVISOR_MAIN_MODE_SWITCH);
        io.set(
            NV_PDISP_FE_SUPERVISOR_HEAD_BASE,
            SV_HEAD_WILL_BLANK | SV_HEAD_WILL_CHANGE_VPLL,
        );
        let h0 = nvdisp_pushbuf::head_base(false, 0);
        io.set(CORE_ASSY_BASE + h0 + HEAD_SET_PIXEL_CLOCK_FREQ, 148_500_000);
        io.set(
            CORE_ASSY_BASE + h0 + HEAD_SET_RASTER_SIZE,
            (1125 << 16) | 2200,
        );
        io.set(CORE_ASSY_BASE + h0 + HEAD_SET_CONTROL_CURSOR, 0x8000_00cf);
        let sor1_off = nvdisp_pushbuf::sor_set_control_off(1);
        io.set(
            CORE_ASSY_BASE + sor1_off,
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A),
        );
        // Window 0 owned by Head 0 in ASSY, none in ARMED; Window 1..7 detached
        io.set(CORE_ASSY_BASE + nvdisp_pushbuf::win_set_control_off(0), 0);
        io.set(
            CORE_ARMED_BASE + nvdisp_pushbuf::win_set_control_off(0),
            WIN_OWNER_NONE,
        );
        for w in 1..8u32 {
            io.set(
                CORE_ASSY_BASE + nvdisp_pushbuf::win_set_control_off(w),
                WIN_OWNER_NONE,
            );
            io.set(
                CORE_ARMED_BASE + nvdisp_pushbuf::win_set_control_off(w),
                WIN_OWNER_NONE,
            );
        }
        // SOR 1 PLL lock ready
        io.set(
            NV_PDISP_SOR_DP_PLL_STATUS_BASE + NV_PDISP_SOR_STRIDE,
            SOR_DP_PLL_STATUS_LOCK,
        );

        let state = read_supervisor_state(&mut io, 4, 4, 8).unwrap();
        assert!(state.mode_switch);
        assert!(state.heads[0].is_attaching());
        assert_eq!(state.heads[0].assy_pclk_khz(), 148_500);
        assert_eq!(state.heads[0].assy_sor_mask, 0b0010);
        assert_eq!(state.heads[0].assy_sor_protocol, SOR_PROTOCOL_DP_A as u8);

        let mut routes = [SorRouteHint::default(); GV100_MAX_SORS];
        routes[1] = SorRouteHint {
            pad_link: 2,
            dp_link_rate: DpLinkRate::Hbr2,
            dp_lane_count: 4,
            enhanced_framing: true,
            enable_hdmi_audio: false,
            hdmi_scdc: HdmiScdcState::NotConfigured,
        };
        let ctx = SupervisorContext {
            total_ihub_entries: 1024,
            sor_routes: routes,
        };

        handle_sv1(&mut io, &state, &ctx, &mut |_| {}).unwrap();
        handle_sv2(&mut io, &state, &ctx, &mut |_| {}).unwrap();
        handle_sv3(&mut io, &state, &ctx, &mut |_| {}).unwrap();

        // Verify 3 supervisor restarts (SV1, SV2, SV3)
        let restarts = io
            .writes
            .iter()
            .filter(|&&(r, v)| r == NV_PDISP_FE_SUPERVISOR_MAIN && v == SUPERVISOR_MAIN_RESTART)
            .count();
        assert_eq!(restarts, 3);

        // Verify CMGR crossbar link 2 -> SOR 1 (`1 + 1 = 2`) and hidden SOR_CTRL (`0x04 | (2 << 3) = 0x14`)
        assert_eq!(
            io.get(NV_PDISP_FE_CMGR_CLK_LINK_CTRL_BASE + 2 * NV_PDISP_FE_CMGR_CLK_LINK_STRIDE),
            2
        );
        assert_eq!(
            io.get(NV_PDISP_FE_CMGR_CLK_SOR_CTRL_BASE + NV_PDISP_SOR_STRIDE),
            0x04 | (2 << 3)
        );
        // Verify IHUB hidden critical watermarks programmed and SF_DP_FLUSH unmuted on SV3
        assert_eq!(io.get(NV_PDISP_IHUB_WINDOW_CRIT_WM_CTL_BASE), 0x6000_0000);
        assert_eq!(io.get(NV_PDISP_SF_DP_FLUSH_BASE), 0); // mute=0, trigger self-cleared
    }

    #[test]
    fn hdmi_2_0_scrambling_above_340mhz_and_dp_teardown_clear_hidden_protocol_ctrl() {
        let mut io = MockV0300Io::new();
        // 1080p60 HDMI 1.4 (148.5 MHz <= 340 MHz): no HDMI 2.0 scrambling, SCDC not required
        configure_hdmi_v0300(&mut io, 0, 0, 148_500, true, HdmiScdcState::NotConfigured).unwrap();
        assert_eq!(
            io.get(NV_PDISP_SF_HDMI_CTRL_BASE),
            SF_HDMI_CTRL_ENABLE
                | SF_HDMI_CTRL_REKEY_DEFAULT
                | SF_HDMI_CTRL_MAX_AC_PACKET_DEFAULT
                | SF_HDMI_CTRL_AUDIO
        );
        assert_eq!(io.get(NV_PDISP_SOR_HDMI2_CTRL_BASE), 0);

        // 4K60 HDMI 2.0 (594 MHz > 340 MHz) without sink SCDC configured MUST fail cleanly!
        let writes_before = io.writes.len();
        assert_eq!(
            configure_hdmi_v0300(&mut io, 1, 2, 594_000, false, HdmiScdcState::NotConfigured),
            Err(NV_ERR_INVALID_STATE)
        );
        assert_eq!(io.writes.len(), writes_before);

        // Once sink SCDC is configured, 594 MHz enables SCRAMBLE | DIV4 | SCRAMBLE_AT_LOADV.
        configure_hdmi_v0300(&mut io, 1, 2, 594_000, false, HdmiScdcState::SinkConfigured).unwrap();
        assert_eq!(
            io.get(NV_PDISP_SOR_HDMI2_CTRL_BASE + 2 * NV_PDISP_SOR_STRIDE),
            SOR_HDMI2_CTRL_SCRAMBLE
                | SOR_HDMI2_CTRL_CLOCK_MODE_DIV4
                | SOR_HDMI2_CTRL_SCRAMBLE_AT_LOADV
        );

        // DP teardown clears SF_DP_LINKCTL[0], masks SOR_DP_LINKCTL with 0xBF00_FFFA,
        // clears hidden SOR_PROTOCOL_CTRL[2:0] (`0x61C5E4`), and clears SOR_DP_PADCTL[3:0].
        io.set(NV_PDISP_SF_DP_LINKCTL_BASE, 0x000f_4101);
        io.set(NV_PDISP_SOR_DP_LINKCTL_BASE, 0xdf0f_ffff);
        io.set(NV_PDISP_SOR_PROTOCOL_CTRL_BASE, 0x0000_00ff);
        io.set(NV_PDISP_SOR_DP_PADCTL_BASE, 0x0040_00ff);
        sor_dp_teardown_v0300(&mut io, 0, 0, Some(0)).unwrap();
        assert_eq!(
            io.get(NV_PDISP_SF_DP_LINKCTL_BASE) & SF_DP_LINKCTL_ENABLE,
            0
        );
        assert_eq!(
            io.get(NV_PDISP_SOR_DP_LINKCTL_BASE),
            0xdf0f_ffff & SOR_DP_LINKCTL_TEARDOWN_MASK
        );
        assert_eq!(io.get(NV_PDISP_SOR_PROTOCOL_CTRL_BASE), 0x0000_00f8);
        assert_eq!(io.get(NV_PDISP_SOR_DP_PADCTL_BASE), 0x0040_00f0);

        // GPU-lost sentinel (0xFFFF_FFFF) must fail cleanly with NV_ERR_GPU_IS_LOST (0x0f).
        io.set(NV_PDISP_SOR_DP_LINKCTL_BASE, u32::MAX);
        assert_eq!(
            sor_dp_teardown_v0300(&mut io, 0, 0, None),
            Err(NV_ERR_GPU_IS_LOST)
        );
    }

    #[test]
    fn clear_exception_allows_all_ones_arg_and_err_words() {
        let mut io = MockV0300Io::new();
        io.set(NV_PDISP_FE_EXCEPT_BASE, (4 << 12) | 0x0308);
        io.set(NV_PDISP_FE_EXCEPTARG_BASE, u32::MAX);
        io.set(NV_PDISP_FE_EXCEPTERR_BASE, u32::MAX);
        io.set(NV_PDISP_FE_EVT_STAT_EXC_OTHER, 1);

        let exc = clear_channel_exception(&mut io, DispChannelId::Core, &mut |_| {}).unwrap();
        assert_eq!(exc.arg, u32::MAX);
        assert_eq!(exc.err_code, 0x00ff_ffff);
        assert_eq!(io.get(NV_PDISP_FE_EVT_STAT_EXC_OTHER), 0);
        assert!(io
            .writes
            .contains(&(NV_PDISP_FE_EXCEPT_BASE, EXCEPT_RESTART_SKIP_TRIGGER)));
    }

    #[test]
    fn alloc_dma_channel_rolls_back_or_reports_state_in_use_when_teardown_unconfirmed() {
        let cfg = DmaChannelAllocConfig {
            channel: DispChannelId::Core,
            pb_pa: 0x1000_0000,
            pb_target: InstMemTarget::PhysNvm,
            client_id: 1,
            subdev_mask: 1,
            intr_during_shutdown: false,
        };

        // Rollback confirms DEALLOC -> returns original error and leaves channel free.
        let mut clean = MockBar0::new();
        clean
            .push_reads(
                NV_PDISP_FE_CHNSTATUS_CORE,
                &[
                    0,
                    CHNSTATUS_CORE_STATE_IDLE << 16,
                    CHNSTATUS_CORE_STATE_IDLE << 16,
                    CHNSTATUS_CORE_STATE_IDLE << 16,
                    0,
                ],
            )
            .fail_writes(CORE_ASSY_BASE + UDISP_DMA_PUT_OFF, NV_ERR_TIMEOUT);
        assert_eq!(
            alloc_dma_channel(&mut clean, &cfg, &mut |_| {}),
            Err(NV_ERR_TIMEOUT)
        );
        assert_eq!(clean.last_write(NV_PDISP_FE_CHNCTL_CORE), Some(0));

        // Rollback cannot confirm DEALLOC -> returns STATE_IN_USE so caller retains pushbuffer.
        let mut stuck = MockBar0::new();
        stuck
            .push_reads(
                NV_PDISP_FE_CHNSTATUS_CORE,
                &[0, CHNSTATUS_CORE_STATE_IDLE << 16],
            )
            .set(NV_PDISP_FE_CHNSTATUS_CORE, CHNSTATUS_CORE_STATE_IDLE << 16)
            .fail_writes(CORE_ASSY_BASE + UDISP_DMA_PUT_OFF, NV_ERR_TIMEOUT);
        assert_eq!(
            alloc_dma_channel(&mut stuck, &cfg, &mut |_| {}),
            Err(NvStatus::STATE_IN_USE)
        );
    }

    #[test]
    fn pdisp_intr_preserves_acknowledged_work_on_later_register_error() {
        let mut io = MockV0300Io::new();
        io.set(
            NV_PDISP_FE_RM_INTR_DISPATCH,
            (1 << 0) | RM_INTR_DISPATCH_CTRL_DISP | RM_INTR_DISPATCH_OR,
        );
        io.set(
            NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING_BASE,
            HEAD_TIMING_LAST_DATA_BIT,
        );
        io.set(
            NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE,
            HEAD_TIMING_LAST_DATA_BIT,
        );
        io.set(NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP, CTRL_DISP_SV2);
        io.set(NV_PDISP_FE_EVT_STAT_CTRL_DISP, CTRL_DISP_SV2);
        // Simulate GPU drop on final OR status read after head 0 and SV2 are already W1C-cleared!
        io.set(NV_PDISP_FE_RM_INTR_STAT_OR, u32::MAX);

        let st = read_and_ack_pdisp_intr(&mut io, 4).unwrap();
        assert_eq!(st.vblank_head_mask, 0x1);
        assert_eq!(st.sv_mask, CTRL_DISP_SV2 as u8);
        assert_eq!(st.partial_error, Some(NV_ERR_GPU_IS_LOST));
    }

    #[test]
    fn dp_training_rejects_short_status_reply_and_exits_training_pattern_on_error() {
        let mut io = MockDpTrainIo::new(0);
        io.short_eq_reply = true;

        let params = DpTrainParams {
            aux_arch: DpAuxArch::Volta,
            aux_port: 0,
            sor: 0,
            sublink: 0,
            is_lane_swapped: false,
            link_rate: DpLinkRate::Hbr2,
            lane_count: 4,
            enhanced_framing: true,
            tps3_supported: true,
            tps4_supported: false,
        };
        assert_eq!(
            train_dp_link_v0300(&mut io, &params, &mut |_| {}),
            Err(NV_ERR_INVALID_DATA)
        );
        // Both SOR_DP_TPG (normal video: scrambler + 8b10b = 0x50/lane) and DPCD 0x102 (0x00)
        // MUST be restored and newly enabled source link/pads unwound on failure!
        assert_eq!(io.dpcd.get(&0x00102).copied(), Some(0x00));
        assert_eq!(io.bar0.get(NV_PDISP_SOR_DP_TPG_BASE), 0x5050_5050);
        assert_eq!(
            io.bar0.get(NV_PDISP_SOR_DP_LINKCTL_BASE) & SOR_DP_LINKCTL_ENABLE,
            0
        );
        assert_eq!(io.bar0.get(NV_PDISP_SOR_DP_PADCTL_BASE) & 0xf, 0);
    }

    #[test]
    fn round2_edge_cases_instmem_rollback_gpu_loss_and_dp_exit_errors() {
        // 1) disp_state_load_v0300 never publishes INST_MEM0/1 if cap reading fails.
        let mut io = MockV0300Io::new();
        io.set(NV_PDISP_FE_HW_SYS_CAP, 0x0000_0f0f);
        io.set(NV_PDISP_FE_HW_SYS_CAPB, 0x0000_00ff);
        io.set(NV_PDISP_FE_MISC_CONFIGA, (8 << 20) | (4 << 8) | 4);
        io.set(NV_PDISP_IHUB_COMMON_CAPA, u32::MAX);
        assert_eq!(
            disp_state_load_v0300(&mut io, 0x1_0000_0000, InstMemTarget::PhysNvm),
            Err(NV_ERR_GPU_IS_LOST)
        );
        assert_eq!(io.get(nvdisp_instmem::NV_PDISP_FE_INST_MEM0), 0);
        assert_eq!(io.get(nvdisp_instmem::NV_PDISP_FE_INST_MEM1), 0);

        // 2) rollback_failed_channel_alloc preserves NV_ERR_GPU_IS_LOST from free_channel.
        let mut drop_io = MockBar0::new();
        drop_io
            .push_reads(
                NV_PDISP_FE_CHNSTATUS_CORE,
                &[0, CHNSTATUS_CORE_STATE_IDLE << 16],
            )
            .set(NV_PDISP_FE_CHNSTATUS_CORE, u32::MAX)
            .push_write_err(CORE_ASSY_BASE + UDISP_DMA_PUT_OFF, NV_ERR_TIMEOUT);
        let cfg = DmaChannelAllocConfig {
            channel: DispChannelId::Core,
            pb_pa: 0x1000_0000,
            pb_target: InstMemTarget::PhysNvm,
            client_id: 1,
            subdev_mask: 1,
            intr_during_shutdown: false,
        };
        assert_eq!(
            alloc_dma_channel(&mut drop_io, &cfg, &mut |_| {}),
            Err(NV_ERR_GPU_IS_LOST)
        );

        // 3) clear_channel_exception preserves captured details if restart poll times out.
        let mut stuck_exc = MockBar0::new();
        stuck_exc
            .set(NV_PDISP_FE_EXCEPT_BASE, (3 << 12) | 0x0240)
            .set(NV_PDISP_FE_EXCEPTARG_BASE, 0x1234_5678)
            .set(NV_PDISP_FE_EXCEPTERR_BASE, 0x99)
            .set(NV_PDISP_FE_EVT_STAT_EXC_OTHER, 1)
            .set_w1c(NV_PDISP_FE_EVT_STAT_EXC_OTHER, u32::MAX);
        let exc =
            clear_channel_exception(&mut stuck_exc, DispChannelId::Core, &mut |_| {}).unwrap();
        assert_eq!(exc.method_offset, 0x0240);
        assert_eq!(exc.reason, 3);
        assert_eq!(exc.arg, 0x1234_5678);
        assert_eq!(exc.err_code, 0x99);
        assert_eq!(exc.restart_error, Some(NV_ERR_TIMEOUT));

        // 4) FE_ERR_ADDR == u32::MAX detects GPU loss via RM_INTR_DISPATCH == u32::MAX,
        //    preserving acknowledged SV2 with partial_error = Some(NV_ERR_GPU_IS_LOST).
        let mut drop_fe = MockBar0::new();
        drop_fe
            .push_reads(
                NV_PDISP_FE_RM_INTR_DISPATCH,
                &[RM_INTR_DISPATCH_CTRL_DISP, u32::MAX],
            )
            .set(
                NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP,
                CTRL_DISP_SV2 | CTRL_DISP_ERROR,
            )
            .set(NV_PDISP_FE_EVT_STAT_CTRL_DISP, CTRL_DISP_SV2)
            .set_w1c(NV_PDISP_FE_EVT_STAT_CTRL_DISP, u32::MAX)
            .set(NV_PDISP_FE_EVT_STAT_ERROR_DISP, 0x1)
            .set_w1c(NV_PDISP_FE_EVT_STAT_ERROR_DISP, u32::MAX)
            .set(NV_PDISP_FE_ERR_ADDR, u32::MAX);
        let st = read_and_ack_pdisp_intr(&mut drop_fe, 4).unwrap();
        assert_eq!(st.sv_mask, CTRL_DISP_SV2 as u8);
        assert_eq!(st.partial_error, Some(NV_ERR_GPU_IS_LOST));

        // 5) train_dp_link_v0300 rejects invalid Volta AUX port 4 BEFORE touching any SOR reg.
        let mut clean_io = MockBar0::new();
        let bad_aux = DpTrainParams {
            aux_arch: DpAuxArch::Volta,
            aux_port: 4,
            sor: 0,
            sublink: 0,
            is_lane_swapped: false,
            link_rate: DpLinkRate::Hbr2,
            lane_count: 4,
            enhanced_framing: true,
            tps3_supported: true,
            tps4_supported: false,
        };
        assert_eq!(
            train_dp_link_v0300(&mut clean_io, &bad_aux, &mut |_| {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(clean_io.writes.is_empty());

        // 6) exit_dp_training_patterns still writes DPCD 0x102 = 0 even if source reset fails,
        //    and surfaces sink reset timeout when training fails and cleanup fails.
        let good_params = DpTrainParams {
            aux_port: 0,
            ..bad_aux
        };
        let mut src_fail = MockDpTrainIo::new(0);
        src_fail.fail_src_none = true;
        assert_eq!(
            exit_dp_training_patterns(&mut src_fail, &good_params, &mut |_| {}),
            Err(NV_ERR_TIMEOUT)
        );
        // Sink reset DPCD 0x102 = 0x00 MUST still have been attempted!
        assert_eq!(src_fail.dpcd_102_writes, std::vec![0x00]);

        // End-to-end: CR training fails (0-filled status -> NV_ERR_INVALID_DATA), then
        // exit_dp_training_patterns times out on DPCD 0x102 = 0 -> CleanupFailed preserves both
        // errors and train_dp_link_v0300 maps it to STATE_IN_USE (distinct from clean timeout!).
        let mut train_and_exit_fail = MockDpTrainIo::new(0);
        train_and_exit_fail.never_lock_cr = true;
        train_and_exit_fail.fail_sink_none = true;
        assert_eq!(
            train_dp_link_v0300_checked(&mut train_and_exit_fail, &good_params, &mut |_| {}),
            Err(DpTrainError::CleanupFailed {
                train_err: NV_ERR_INVALID_DATA,
                cleanup_err: NV_ERR_TIMEOUT,
            })
        );
        assert!(train_and_exit_fail.dpcd_102_writes.contains(&0x00));
        assert_eq!(
            train_and_exit_fail.bar0.get(NV_PDISP_SOR_DP_LINKCTL_BASE) & SOR_DP_LINKCTL_ENABLE,
            0
        );
        assert_eq!(
            train_and_exit_fail.bar0.get(NV_PDISP_SOR_DP_PADCTL_BASE) & 0xf,
            0
        );

        let mut train_and_exit_status = MockDpTrainIo::new(0);
        train_and_exit_status.never_lock_cr = true;
        train_and_exit_status.fail_sink_none = true;
        assert_eq!(
            train_dp_link_v0300(&mut train_and_exit_status, &good_params, &mut |_| {}),
            Err(NvStatus::STATE_IN_USE)
        );
    }

    #[test]
    fn round3_instmem_channel_gpu_loss_vpll_sor_clk_sst_bw_and_sv2_routes() {
        // 1) disp_state_load_v0300 distinguishes clean INST_MEM1 rollback from failed invalidation.
        let mk_instmem_io = |fail_invalidate: bool| {
            let mut bar0 = MockBar0::new();
            bar0.set(NV_PDISP_FE_HW_SYS_CAP, 0x0000_0f0f)
                .set(NV_PDISP_FE_HW_SYS_CAPB, 0x0000_00ff)
                .set(NV_PDISP_FE_MISC_CONFIGA, (8 << 20) | (4 << 8) | 4)
                .set(NV_PDISP_FE_LOCK_CAPS, FE_LOCK_CAPS_LOCKED)
                .fail_writes(nvdisp_instmem::NV_PDISP_FE_INST_MEM1, NV_ERR_TIMEOUT);
            if fail_invalidate {
                bar0.write_seqs
                    .entry(nvdisp_instmem::NV_PDISP_FE_INST_MEM0)
                    .or_default()
                    .push_back(Ok(()));
                bar0.push_write_err(nvdisp_instmem::NV_PDISP_FE_INST_MEM0, NvStatus(0x55));
            }
            bar0
        };
        assert_eq!(
            disp_state_load_v0300(
                &mut mk_instmem_io(false),
                0x1_0000_0000,
                InstMemTarget::PhysNvm
            ),
            Err(NV_ERR_TIMEOUT)
        );
        assert_eq!(
            disp_state_load_v0300(
                &mut mk_instmem_io(true),
                0x1_0000_0000,
                InstMemTarget::PhysNvm
            ),
            Err(NvStatus::STATE_IN_USE)
        );

        // 2) Core takeover & free_channel do NOT issue abort MMIO writes on GPU loss.
        let mut take_io = MockBar0::new();
        take_io.push_reads(
            NV_PDISP_FE_CHNSTATUS_CORE,
            &[CHNSTATUS_CORE_STATE_EFI_MIN << 16, u32::MAX],
        );
        let core_cfg = DmaChannelAllocConfig {
            channel: DispChannelId::Core,
            pb_pa: 0x1000_0000,
            pb_target: InstMemTarget::PhysNvm,
            client_id: 1,
            subdev_mask: 1,
            intr_during_shutdown: false,
        };
        assert_eq!(
            alloc_dma_channel(&mut take_io, &core_cfg, &mut |_| {}),
            Err(NV_ERR_GPU_IS_LOST)
        );
        // Only the initial CHNCTL=0 write happened — NO TRASH_ABORT_PUT fallback write!
        assert_eq!(take_io.writes, std::vec![(NV_PDISP_FE_CHNCTL_CORE, 0)]);

        let mut free_io = MockBar0::new();
        free_io.push_reads(
            NV_PDISP_FE_CHNSTATUS_CORE,
            &[CHNSTATUS_CORE_STATE_IDLE << 16, u32::MAX],
        );
        assert_eq!(
            free_channel(&mut free_io, DispChannelId::Core, &mut |_| {}),
            Err(NV_ERR_GPU_IS_LOST)
        );
        assert!(free_io.writes.is_empty());

        // 3) solve_vpll_v0300 keeps actual post-rounding synthesized VCO inside [600, 1620] MHz!
        let c10 = solve_vpll_v0300(10_000, VPLL_REF_XTAL_KHZ).unwrap();
        let exact_vco_num_8192: u128 = if c10.en_sdm {
            u128::from(VPLL_REF_XTAL_KHZ)
                * ((i64::from(c10.ndiv) * 8192 + 4096 + i64::from(c10.sdm_din)) as u128)
        } else {
            u128::from(VPLL_REF_XTAL_KHZ) * u128::from(c10.ndiv) * 8192u128
        };
        let vco_scale = u128::from(c10.mdiv) * 8192u128;
        assert!(exact_vco_num_8192 >= u128::from(VPLL_VCO_MIN_KHZ) * vco_scale);
        assert!(exact_vco_num_8192 <= u128::from(VPLL_VCO_MAX_KHZ) * vco_scale);

        // 4) configure_sor_clock validates pad_link BEFORE writing FE_CMGR_CLK_SOR.
        let mut sor_clk_io = MockV0300Io::new();
        assert_eq!(
            configure_sor_clock(
                &mut sor_clk_io,
                0,
                &SorClkConfig {
                    head: Some(0),
                    pad_link: Some(6),
                    link_speed: DpLinkRate::Hbr2.code(),
                    mode_bypass: 1,
                    clk_source: 2,
                    div: 0,
                    pll_ref_div: 0,
                    safe_mode: false,
                }
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(sor_clk_io.writes.is_empty());
        // Valid pad link 5 still writes both registers.
        configure_sor_clock(
            &mut sor_clk_io,
            0,
            &SorClkConfig {
                head: Some(0),
                pad_link: Some(5),
                link_speed: DpLinkRate::Hbr2.code(),
                mode_bypass: 1,
                clk_source: 2,
                div: 0,
                pll_ref_div: 0,
                safe_mode: false,
            },
        )
        .unwrap();
        assert_eq!(sor_clk_io.writes.len(), 2);
        assert_eq!(
            sor_clk_io.get(NV_PDISP_FE_CMGR_CLK_SOR_CTRL_BASE),
            CMGR_CLK_SOR_CTRL_FDBK_OVR_EN | (5 << CMGR_CLK_SOR_CTRL_LINK_SHIFT)
        );

        // 5) sf_dp_configure_v0300 rejects over-capacity SST stream (148.5 MHz @ 24 bpp on 2 RBR
        //    lanes) with 0 writes, while 4 RBR lanes succeeds!
        let mut sf_io = MockV0300Io::new();
        assert_eq!(
            sf_dp_configure_v0300(
                &mut sf_io,
                0,
                &SfDpConfig {
                    lane_count: 2,
                    enhanced_framing: true,
                    tu_size: 64,
                    pixel_clock_khz: 148_500,
                    link_rate: DpLinkRate::Rbr,
                    bpp: 24,
                }
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(sf_io.writes.is_empty());
        sf_dp_configure_v0300(
            &mut sf_io,
            0,
            &SfDpConfig {
                lane_count: 4,
                enhanced_framing: true,
                tu_size: 64,
                pixel_clock_khz: 148_500,
                link_rate: DpLinkRate::Rbr,
                bpp: 24,
            },
        )
        .unwrap();
        assert_ne!(
            sf_io.get(NV_PDISP_SF_DP_LINKCTL_BASE) & SF_DP_LINKCTL_ENABLE,
            0
        );

        // 6) handle_sv2 moves Head 0 between DP SORs in BOTH SOR index orders (1->0 and 0->1)
        //    with distinct pad links, keeping SF_DP_LINKCTL_ENABLE set on Head 0!
        for (old_sor, new_sor) in [(1usize, 0usize), (0usize, 1usize)] {
            let mut io = MockV0300Io::new();
            io.set(
                NV_PDISP_SOR_DP_PLL_STATUS_BASE + (new_sor as u32) * NV_PDISP_SOR_STRIDE,
                SOR_DP_PLL_STATUS_LOCK,
            );
            let mut state = SupervisorState {
                mode_switch: true,
                num_heads: 4,
                num_sors: 4,
                num_windows: 8,
                assy_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
                armed_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
                ..SupervisorState::default()
            };
            state.heads[0].assy_pclk_hz = 148_500_000;
            state.heads[0].assy_sor_mask = 1u8 << new_sor;
            state.heads[0].armed_sor_mask = 1u8 << old_sor;
            state.armed_sor_ctrl[old_sor] =
                nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
            state.assy_sor_ctrl[new_sor] =
                nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);

            let mut routes = [SorRouteHint::default(); GV100_MAX_SORS];
            routes[old_sor].pad_link = 2;
            routes[new_sor].pad_link = 3;
            let ctx = SupervisorContext {
                total_ihub_entries: 0,
                sor_routes: routes,
            };
            handle_sv2(&mut io, &state, &ctx, &mut |_| {}).unwrap();
            assert_ne!(
                io.get(NV_PDISP_SF_DP_LINKCTL_BASE) & SF_DP_LINKCTL_ENABLE,
                0,
                "SF_DP_LINKCTL_ENABLE cleared when moving SOR {} -> {}",
                old_sor,
                new_sor
            );
            assert_eq!(
                io.get(NV_PDISP_FE_CMGR_CLK_LINK_CTRL_BASE + 2 * NV_PDISP_FE_CMGR_CLK_LINK_STRIDE),
                0
            );
            assert_eq!(
                io.get(NV_PDISP_FE_CMGR_CLK_LINK_CTRL_BASE + 3 * NV_PDISP_FE_CMGR_CLK_LINK_STRIDE),
                1 + new_sor as u32
            );
        }

        // 7) handle_sv2 rejects conflicting active pad assignments (with 0 writes), while allowing
        //    pad reuse when the old route on that pad is being released in the same modeset.
        let mut conflict_io = MockV0300Io::new();
        let mut conflict_state = SupervisorState {
            mode_switch: true,
            num_heads: 4,
            num_sors: 4,
            num_windows: 8,
            assy_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
            armed_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
            ..SupervisorState::default()
        };
        conflict_state.heads[0].assy_pclk_hz = 148_500_000;
        conflict_state.heads[1].assy_pclk_hz = 148_500_000;
        conflict_state.assy_sor_ctrl[0] =
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        conflict_state.assy_sor_ctrl[1] =
            nvdisp_pushbuf::pack_sor_set_control(0x2, SOR_PROTOCOL_DP_A);
        let default_ctx = SupervisorContext {
            total_ihub_entries: 0,
            sor_routes: [SorRouteHint::default(); GV100_MAX_SORS], // both default to pad_link 0!
        };
        assert_eq!(
            handle_sv2(&mut conflict_io, &conflict_state, &default_ctx, &mut |_| {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(conflict_io.writes.is_empty());

        // Reusing pad 0 when SOR 1 releases pad 0 and SOR 0 claims pad 0 succeeds!
        let mut reuse_io = MockV0300Io::new();
        reuse_io.set(NV_PDISP_SOR_DP_PLL_STATUS_BASE, SOR_DP_PLL_STATUS_LOCK);
        let mut reuse_state = SupervisorState {
            mode_switch: true,
            num_heads: 4,
            num_sors: 4,
            num_windows: 8,
            assy_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
            armed_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
            ..SupervisorState::default()
        };
        reuse_state.heads[0].assy_pclk_hz = 148_500_000;
        reuse_state.armed_sor_ctrl[1] =
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        reuse_state.assy_sor_ctrl[0] = nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        handle_sv2(&mut reuse_io, &reuse_state, &default_ctx, &mut |_| {}).unwrap();
        assert_eq!(reuse_io.get(NV_PDISP_FE_CMGR_CLK_LINK_CTRL_BASE), 1); // pad 0 -> SOR 0

        // 8) handle_sv2 rejects unsupported attached SOR protocol (LVDS = 0x0) and HDMI 2.0 >340 MHz
        //    without SCDC BEFORE touching any register or restarting SV2, while accepting low-rate HDMI.
        let mut lvds_io = MockV0300Io::new();
        let mut lvds_state = SupervisorState {
            mode_switch: true,
            num_heads: 4,
            num_sors: 4,
            num_windows: 8,
            assy_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
            armed_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
            ..SupervisorState::default()
        };
        lvds_state.heads[0].assy_pclk_hz = 148_500_000;
        lvds_state.assy_sor_ctrl[0] = nvdisp_pushbuf::pack_sor_set_control(0x1, 0x0); // LVDS!
        assert_eq!(
            handle_sv2(&mut lvds_io, &lvds_state, &default_ctx, &mut |_| {}),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert!(lvds_io.writes.is_empty());

        // High-rate HDMI (594 MHz) without SCDC rejected upfront with 0 writes; low-rate (148.5 MHz) passes.
        let mut hdmi_io = MockV0300Io::new();
        hdmi_io.set(NV_PDISP_SOR_DP_PLL_STATUS_BASE, SOR_DP_PLL_STATUS_LOCK);
        let mut hdmi_state = lvds_state;
        hdmi_state.heads[0].assy_pclk_hz = 594_000_000;
        hdmi_state.assy_sor_ctrl[0] =
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_SINGLE_TMDS_A);
        assert_eq!(
            handle_sv2(&mut hdmi_io, &hdmi_state, &default_ctx, &mut |_| {}),
            Err(NV_ERR_INVALID_STATE)
        );
        assert!(hdmi_io.writes.is_empty());

        hdmi_state.heads[0].assy_pclk_hz = 148_500_000;
        handle_sv2(&mut hdmi_io, &hdmi_state, &default_ctx, &mut |_| {}).unwrap();
        assert_eq!(hdmi_io.get(NV_PDISP_SOR_HDMI2_CTRL_BASE), 0);
    }

    #[test]
    fn round4_preflight_unload_dp_unwind_and_sv2_contracts() {
        // 1) disp_state_load_v0300 rejects unaligned instmem_pa at entry with 0 MMIO ops.
        let mut load_io = MockBar0::new();
        assert_eq!(
            disp_state_load_v0300(&mut load_io, 0x10001, InstMemTarget::PhysNvm),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(load_io.reads.is_empty());
        assert!(load_io.writes.is_empty());

        // 2) disp_state_unload_v0300 still masks PMC & invalidates INST_MEM0 after recoverable IRQ
        //    failure (preserving IRQ error), reports STATE_IN_USE on unconfirmed invalidation, and
        //    stops immediately on GPU loss without issuing later writes.
        let mut unload_ok = MockBar0::new();
        unload_ok
            .set(
                nvdisp_instmem::NV_PDISP_FE_INST_MEM0,
                InstMemTarget::PhysNvm.inst_mem0_valid(),
            )
            .fail_writes(NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE, NV_ERR_TIMEOUT);
        assert_eq!(
            disp_state_unload_v0300(&mut unload_ok, 4),
            Err(NV_ERR_TIMEOUT)
        );
        assert_eq!(
            unload_ok.last_write(NV_PMC_INTR_EN_CLEAR_0),
            Some(NV_PMC_INTR_PDISP)
        );
        assert_eq!(
            unload_ok.get(nvdisp_instmem::NV_PDISP_FE_INST_MEM0),
            nvdisp_instmem::INST_MEM0_STATUS_INVALID
        );

        let mut unload_stuck = MockBar0::new();
        unload_stuck
            .set(
                nvdisp_instmem::NV_PDISP_FE_INST_MEM0,
                InstMemTarget::PhysNvm.inst_mem0_valid(),
            )
            .set_read_only(nvdisp_instmem::NV_PDISP_FE_INST_MEM0)
            .fail_writes(NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE, NV_ERR_TIMEOUT);
        assert_eq!(
            disp_state_unload_v0300(&mut unload_stuck, 4),
            Err(NvStatus::STATE_IN_USE)
        );

        let mut unload_lost = MockBar0::new();
        unload_lost.fail_writes(NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE, NV_ERR_GPU_IS_LOST);
        assert_eq!(
            disp_state_unload_v0300(&mut unload_lost, 4),
            Err(NV_ERR_GPU_IS_LOST)
        );
        assert_eq!(unload_lost.last_write(NV_PMC_INTR_EN_CLEAR_0), None);
        assert_eq!(
            unload_lost.last_write(nvdisp_instmem::NV_PDISP_FE_INST_MEM0),
            None
        );

        // 3) configure_hdmi_v0300 rejects low-rate mode when SinkConfigured (high->low mismatch).
        let mut hdmi_io = MockBar0::new();
        assert_eq!(
            configure_hdmi_v0300(
                &mut hdmi_io,
                0,
                0,
                148_500,
                false,
                HdmiScdcState::SinkConfigured
            ),
            Err(NV_ERR_INVALID_STATE)
        );
        assert!(hdmi_io.writes.is_empty());

        // 4) train_dp_link_v0300_checked unwinds SOR_DP_LINKCTL & SOR_DP_PADCTL when the initial
        //    D0 AUX write fails (sink disconnected -> HPD == 0), and skips unwind on GPU loss.
        let dp_params = DpTrainParams {
            aux_arch: DpAuxArch::Volta,
            aux_port: 0,
            sor: 0,
            sublink: 0,
            is_lane_swapped: false,
            link_rate: DpLinkRate::Hbr2,
            lane_count: 4,
            enhanced_framing: true,
            tps3_supported: true,
            tps4_supported: false,
        };
        let aux_base = DpAuxArch::Volta.port_base(0).unwrap();
        let mut disc_io = MockBar0::new();
        disc_io
            .set(NV_PDISP_SOR_DP_PLL_STATUS_BASE, SOR_DP_PLL_STATUS_LOCK)
            .set_read_only(NV_PDISP_SOR_PWR_BASE)
            .set_read_only(NV_PDISP_SOR_LANE_SEQ_CTL_BASE)
            // HPD_STATUS bit 28 = 0 -> first D0 AUX write fails with NV_ERR_INVALID_STATE!
            .set(aux_base + DP_AUX_STAT, 0);
        assert_eq!(
            train_dp_link_v0300_checked(&mut disc_io, &dp_params, &mut |_| {}),
            Err(DpTrainError::Clean(NV_ERR_INVALID_STATE))
        );
        assert_eq!(
            disc_io.get(NV_PDISP_SOR_DP_LINKCTL_BASE) & SOR_DP_LINKCTL_ENABLE,
            0
        );
        assert_eq!(
            disc_io.get(NV_PDISP_SOR_DP_PADCTL_BASE) & (0xf | SOR_DP_PADCTL_TX_PU_ENABLE),
            0
        );

        // Retraining an already-active HBR2 link at HBR3 preserves pre-existing SOR_DP_LINKCTL,
        // SOR_DP_PADCTL, SOR_DP_SPARE, and FE_CMGR_CLK_SOR on AUX failure rather than leaving the
        // source clocked or configured for the failed rate.
        let active_lc = SOR_DP_LINKCTL_ENABLE
            | SOR_DP_LINKCTL_ENHANCEDFRAME
            | (0xf << SOR_DP_LINKCTL_LANECOUNT_SHIFT);
        let active_pad = SOR_DP_PADCTL_TX_PU_ENABLE | 0xf;
        let active_spare = SOR_DP_SPARE_PANEL_INTERNAL;
        let active_clk_sor = (u32::from(DpLinkRate::Hbr2.code()) << 18) | 0x5;
        let retrain_hbr3 = DpTrainParams {
            link_rate: DpLinkRate::Hbr3,
            ..dp_params
        };
        let mut active_io = MockBar0::new();
        active_io
            .set(NV_PDISP_SOR_DP_PLL_STATUS_BASE, SOR_DP_PLL_STATUS_LOCK)
            .set(NV_PDISP_SOR_DP_LINKCTL_BASE, active_lc)
            .set(NV_PDISP_SOR_DP_PADCTL_BASE, active_pad)
            .set(NV_PDISP_SOR_DP_SPARE_BASE, active_spare)
            .set(NV_PDISP_FE_CMGR_CLK_SOR_BASE, active_clk_sor)
            .set_read_only(NV_PDISP_SOR_PWR_BASE)
            .set_read_only(NV_PDISP_SOR_LANE_SEQ_CTL_BASE)
            .set(aux_base + DP_AUX_STAT, 0);
        assert_eq!(
            train_dp_link_v0300_checked(&mut active_io, &retrain_hbr3, &mut |_| {}),
            Err(DpTrainError::Clean(NV_ERR_INVALID_STATE))
        );
        assert_eq!(active_io.get(NV_PDISP_SOR_DP_LINKCTL_BASE), active_lc);
        assert_eq!(active_io.get(NV_PDISP_SOR_DP_PADCTL_BASE), active_pad);
        assert_eq!(active_io.get(NV_PDISP_SOR_DP_SPARE_BASE), active_spare);
        assert_eq!(active_io.get(NV_PDISP_FE_CMGR_CLK_SOR_BASE), active_clk_sor);

        // When retraining an active HBR2 link at HBR3 reaches DPCD 0x100 (sink now configured for
        // HBR3) and then fails CR/EQ, source registers & training patterns unwind cleanly, AND
        // the error reports `SinkLinkModified` (NOT `Clean`) so callers know the old HBR2 link
        // is no longer usable without a successful fallback/retrain.
        let mut post_dpcd_fail = MockDpTrainIo::new(0);
        post_dpcd_fail.never_lock_cr = true;
        post_dpcd_fail
            .bar0
            .set(NV_PDISP_SOR_DP_LINKCTL_BASE, active_lc)
            .set(NV_PDISP_SOR_DP_PADCTL_BASE, active_pad)
            .set(NV_PDISP_SOR_DP_SPARE_BASE, active_spare)
            .set(NV_PDISP_FE_CMGR_CLK_SOR_BASE, active_clk_sor);
        assert_eq!(
            train_dp_link_v0300_checked(&mut post_dpcd_fail, &retrain_hbr3, &mut |_| {}),
            Err(DpTrainError::SinkLinkModified(NV_ERR_INVALID_DATA))
        );
        // Sink received HBR3 (0x1e) at DPCD 0x100 while training patterns exited cleanly (0x00)
        // and source registers unwound so a fallback train at HBR2 can proceed cleanly.
        assert_eq!(
            post_dpcd_fail.dpcd.get(&0x100),
            Some(&DpLinkRate::Hbr3.code())
        );
        assert_eq!(post_dpcd_fail.dpcd_102_writes.last(), Some(&0x00));
        assert_eq!(
            post_dpcd_fail.bar0.get(NV_PDISP_FE_CMGR_CLK_SOR_BASE),
            active_clk_sor
        );
        // Fallback train at HBR2 succeeds cleanly after cleanup and re-syncs DPCD 0x100.
        post_dpcd_fail.never_lock_cr = false;
        let fallback = train_dp_link_v0300_checked(&mut post_dpcd_fail, &dp_params, &mut |_| {})
            .expect("fallback HBR2 train must succeed after SinkLinkModified cleanup");
        assert_eq!(fallback.link_rate, DpLinkRate::Hbr2);
        assert_eq!(
            post_dpcd_fail.dpcd.get(&0x100),
            Some(&DpLinkRate::Hbr2.code())
        );

        // Post-submission AUX error bits (RX_ERROR -> NV_ERR_INVALID_DATA after TRANSACTREQ) on
        // DPCD 0x100 write MUST classify as `SinkLinkModified`, whereas a clean zero-byte NACK
        // (`REPLY_NACK << 16`, `M == 0`) confirms rejection and stays `Clean`.
        let mut post_submit_err = MockDpTrainIo::new(0);
        post_submit_err.aux_100_stat_override = Some(DP_AUX_STAT_HPD_STATUS | 0x200);
        assert_eq!(
            train_dp_link_v0300_checked(&mut post_submit_err, &retrain_hbr3, &mut |_| {}),
            Err(DpTrainError::SinkLinkModified(NV_ERR_INVALID_DATA))
        );
        let mut clean_nack = MockDpTrainIo::new(0);
        clean_nack.aux_100_stat_override = Some(DP_AUX_STAT_HPD_STATUS | (1 << 16));
        assert_eq!(
            train_dp_link_v0300_checked(&mut clean_nack, &retrain_hbr3, &mut |_| {}),
            Err(DpTrainError::Clean(NV_ERR_INVALID_DATA))
        );
        // Partial-write NACK (`M == 1` byte written before NACK) still classifies as `SinkLinkModified`.
        let mut partial_nack = MockDpTrainIo::new(0);
        partial_nack.aux_100_stat_override = Some(DP_AUX_STAT_HPD_STATUS | (1 << 16) | 1);
        assert_eq!(
            train_dp_link_v0300_checked(&mut partial_nack, &retrain_hbr3, &mut |_| {}),
            Err(DpTrainError::SinkLinkModified(NV_ERR_INVALID_DATA))
        );

        // When CR+EQ succeed, pattern exit times out, and LINKCTL unwind also fails with a
        // distinct recoverable error, train_err holds exit_err and cleanup_err holds unwind_err!
        let mut exit_and_unwind = MockDpTrainIo::new(0);
        exit_and_unwind.fail_sink_none = true;
        // Write 1 to SOR_DP_LINKCTL (setup) succeeds; Write 2 (unwind) fails with 0x77.
        exit_and_unwind
            .bar0
            .write_seqs
            .entry(NV_PDISP_SOR_DP_LINKCTL_BASE)
            .or_default()
            .push_back(Ok(()));
        exit_and_unwind
            .bar0
            .push_write_err(NV_PDISP_SOR_DP_LINKCTL_BASE, NvStatus(0x77));
        assert_eq!(
            train_dp_link_v0300_checked(&mut exit_and_unwind, &dp_params, &mut |_| {}),
            Err(DpTrainError::CleanupFailed {
                train_err: NV_ERR_TIMEOUT,
                cleanup_err: NvStatus(0x77),
            })
        );
        // When CR+EQ succeed, pattern exit fails, and unwind succeeds, cleanup_err stays exit_err.
        let mut exit_only_fail = MockDpTrainIo::new(0);
        exit_only_fail.fail_sink_none = true;
        assert_eq!(
            train_dp_link_v0300_checked(&mut exit_only_fail, &dp_params, &mut |_| {}),
            Err(DpTrainError::CleanupFailed {
                train_err: NV_ERR_TIMEOUT,
                cleanup_err: NV_ERR_TIMEOUT,
            })
        );

        let mut lost_aux = MockBar0::new();
        lost_aux
            .set(NV_PDISP_SOR_DP_PLL_STATUS_BASE, SOR_DP_PLL_STATUS_LOCK)
            .set_read_only(NV_PDISP_SOR_PWR_BASE)
            .set_read_only(NV_PDISP_SOR_LANE_SEQ_CTL_BASE)
            .set(aux_base + DP_AUX_STAT, u32::MAX);
        let lost_err = train_dp_link_v0300_checked(&mut lost_aux, &dp_params, &mut |_| {});
        assert_eq!(
            lost_err,
            Err(DpTrainError::CleanupFailed {
                train_err: NV_ERR_GPU_IS_LOST,
                cleanup_err: NV_ERR_GPU_IS_LOST,
            })
        );
        assert_eq!(lost_err.unwrap_err().into_status(), NV_ERR_GPU_IS_LOST);
        // No cleanup writes after GPU loss (SOR_DP_LINKCTL was written once, never unwound).
        assert_eq!(lost_aux.writes_to(NV_PDISP_SOR_DP_LINKCTL_BASE).len(), 1);

        // 5) handle_sv2 preflight rejects:
        //    (a) two DP routes selecting the same head (distinct pads),
        //    (b) in-place active DP SOR retarget to a different head/sublink,
        //    (c) insufficient IHUB mempool capacity (16 entries with 1 cursor + 1 window),
        //    all with 0 MMIO writes!
        let mut base_state = SupervisorState {
            mode_switch: true,
            num_heads: 4,
            num_sors: 4,
            num_windows: 8,
            assy_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
            armed_win_owner: [WIN_OWNER_NONE as u8; GV100_MAX_WINDOWS],
            ..SupervisorState::default()
        };
        base_state.heads[0].assy_pclk_hz = 148_500_000;
        base_state.heads[1].assy_pclk_hz = 148_500_000;

        let mut routes = [SorRouteHint::default(); GV100_MAX_SORS];
        routes[0].pad_link = 2;
        routes[1].pad_link = 3;
        let ctx_no_ihub = SupervisorContext {
            total_ihub_entries: 0,
            sor_routes: routes,
        };

        // (a) Two DP SORs targeting Head 0 on distinct pads -> INVALID_ARGUMENT, 0 writes.
        let mut shared_head = base_state;
        shared_head.assy_sor_ctrl[0] = nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        shared_head.assy_sor_ctrl[1] = nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        let mut io_a = MockBar0::new();
        assert_eq!(
            handle_sv2(&mut io_a, &shared_head, &ctx_no_ihub, &mut |_| {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(io_a.writes.is_empty());

        // (b) Active DP SOR 0 retargeted from Head 0 -> Head 1 (or DP_A -> DP_B) -> STATE_IN_USE, 0 writes.
        let mut retarget_head = base_state;
        retarget_head.armed_sor_ctrl[0] =
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        retarget_head.assy_sor_ctrl[0] =
            nvdisp_pushbuf::pack_sor_set_control(0x2, SOR_PROTOCOL_DP_A);
        let mut io_b1 = MockBar0::new();
        assert_eq!(
            handle_sv2(&mut io_b1, &retarget_head, &ctx_no_ihub, &mut |_| {}),
            Err(NvStatus::STATE_IN_USE)
        );
        assert!(io_b1.writes.is_empty());

        let mut retarget_sub = base_state;
        retarget_sub.armed_sor_ctrl[0] =
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        retarget_sub.assy_sor_ctrl[0] =
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_B);
        let mut io_b2 = MockBar0::new();
        assert_eq!(
            handle_sv2(&mut io_b2, &retarget_sub, &ctx_no_ihub, &mut |_| {}),
            Err(NvStatus::STATE_IN_USE)
        );
        assert!(io_b2.writes.is_empty());

        // (c) Insufficient IHUB entries (16 total, 1 cursor = 16, 1 window = 0) fails in preflight!
        let mut ihub_short = base_state;
        ihub_short.heads[0].assy_cursor_enabled = true;
        ihub_short.heads[0].assy_sor_mask = 1;
        ihub_short.assy_sor_ctrl[0] = nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        ihub_short.assy_win_owner[0] = 0;
        let ctx_short_ihub = SupervisorContext {
            total_ihub_entries: 16,
            sor_routes: routes,
        };
        let mut io_c = MockBar0::new();
        assert_eq!(
            handle_sv2(&mut io_c, &ihub_short, &ctx_short_ihub, &mut |_| {}),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
        assert!(io_c.writes.is_empty());

        // (d) Multi-head DP SOR owner mask (0x03) is rejected upfront with 0 MMIO writes!
        let mut multi_dp = base_state;
        multi_dp.assy_sor_ctrl[0] = nvdisp_pushbuf::pack_sor_set_control(0x3, SOR_PROTOCOL_DP_A);
        multi_dp.assy_sor_ctrl[1] = nvdisp_pushbuf::pack_sor_set_control(0x2, SOR_PROTOCOL_DP_A);
        let mut io_d = MockBar0::new();
        assert_eq!(
            handle_sv2(&mut io_d, &multi_dp, &ctx_no_ihub, &mut |_| {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(io_d.writes.is_empty());

        // (e) Shared `preflight_sv2_v0300` rejects invalid 3-lane DP and invalid detaching pad
        //     even with `check_hdmi_scdc = false`, while permitting an unconfigured high-rate TMDS
        //     route before SCDC programming (and rejecting it when `check_hdmi_scdc = true`).
        let mut bad_lanes_routes = routes;
        bad_lanes_routes[0].dp_lane_count = 3;
        let mut dp_one = base_state;
        dp_one.assy_sor_ctrl[0] = nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        assert_eq!(
            preflight_sv2_v0300(
                &dp_one,
                &SupervisorContext {
                    total_ihub_entries: 0,
                    sor_routes: bad_lanes_routes,
                },
                false,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        let mut bad_detach_routes = routes;
        bad_detach_routes[0].pad_link = GV100_MAX_PAD_LINKS as u8;
        let mut detach_state = base_state;
        detach_state.armed_sor_ctrl[0] =
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_DP_A);
        assert_eq!(
            preflight_sv2_v0300(
                &detach_state,
                &SupervisorContext {
                    total_ihub_entries: 0,
                    sor_routes: bad_detach_routes,
                },
                false,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        let mut hdmi_4k = base_state;
        hdmi_4k.heads[0].assy_pclk_hz = 594_000_000;
        hdmi_4k.assy_sor_ctrl[0] =
            nvdisp_pushbuf::pack_sor_set_control(0x1, SOR_PROTOCOL_SINGLE_TMDS_A);
        let mut hdmi_routes = routes;
        hdmi_routes[0].hdmi_scdc = HdmiScdcState::NotConfigured;
        let hdmi_ctx = SupervisorContext {
            total_ihub_entries: 0,
            sor_routes: hdmi_routes,
        };
        assert_eq!(preflight_sv2_v0300(&hdmi_4k, &hdmi_ctx, false), Ok(None));
        assert_eq!(
            preflight_sv2_v0300(&hdmi_4k, &hdmi_ctx, true),
            Err(NV_ERR_INVALID_STATE)
        );
    }

    #[test]
    fn pdisp_intr_sets_any_acked_for_head_errors_and_retry_restart_skips_evt_stat() {
        // Head-error-only CTRL_DISP_ERROR sets `any_acked = true` and leaves `partial_error = None`.
        let mut io = MockV0300Io::new();
        io.set(NV_PDISP_FE_RM_INTR_DISPATCH, RM_INTR_DISPATCH_CTRL_DISP);
        io.set(NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP, CTRL_DISP_ERROR);
        io.set(NV_PDISP_HEAD_ERR_STAT_BASE + NV_PDISP_HEAD_STRIDE, 0x04);
        let st = read_and_ack_pdisp_intr(&mut io, 4).unwrap();
        assert!(st.any_acked);
        assert_eq!(st.partial_error, None);
        assert_eq!(st.head_errors[1], 0x04);

        // `retry_channel_exception_restart` writes ONLY `EXCEPT_RESTART_SKIP_TRIGGER` for
        // cursor channel 73 (`<= MAX_EXCEPT_CHANNEL_INDEX = 80`) and never touches `EVT_STAT`.
        let mut rio = MockV0300Io::new();
        let chn = DispChannelId::CursorImm(0).channel_num().unwrap();
        assert_eq!(chn, 73);
        retry_channel_exception_restart(&mut rio, chn, &mut |_| {}).unwrap();
        let exp_reg = NV_PDISP_FE_EXCEPT_BASE + chn * NV_PDISP_FE_EXCEPT_STRIDE;
        assert_eq!(
            rio.writes,
            std::vec![(exp_reg, EXCEPT_RESTART_SKIP_TRIGGER)]
        );
        assert_eq!(
            retry_channel_exception_restart(&mut rio, MAX_EXCEPT_CHANNEL_INDEX + 1, &mut |_| {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Poll read failure AFTER a successful `SKIP` trigger write MUST report `NV_ERR_TIMEOUT`
        // (submitted-but-unconfirmed) rather than a generic write error so callers never re-issue
        // a second `EXCEPT_RESTART_SKIP_TRIGGER`, while `GPU_IS_LOST` and write failures remain
        // distinct.
        struct PollFailIo {
            write_err: Option<NvStatus>,
            read_err: NvStatus,
            writes: u32,
        }
        impl RegisterIo for PollFailIo {
            fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
                Err(self.read_err)
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                self.writes += 1;
                match self.write_err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
        }
        let mut poll_invalid = PollFailIo {
            write_err: None,
            read_err: NV_ERR_INVALID_STATE,
            writes: 0,
        };
        assert_eq!(
            retry_channel_exception_restart(&mut poll_invalid, chn, &mut |_| {}),
            Err(NV_ERR_TIMEOUT)
        );
        assert_eq!(poll_invalid.writes, 1);

        let mut poll_lost = PollFailIo {
            write_err: None,
            read_err: NV_ERR_GPU_IS_LOST,
            writes: 0,
        };
        assert_eq!(
            retry_channel_exception_restart(&mut poll_lost, chn, &mut |_| {}),
            Err(NV_ERR_GPU_IS_LOST)
        );

        let mut write_failed = PollFailIo {
            write_err: Some(NV_ERR_INVALID_STATE),
            read_err: NV_ERR_TIMEOUT,
            writes: 0,
        };
        assert_eq!(
            retry_channel_exception_restart(&mut write_failed, chn, &mut |_| {}),
            Err(NV_ERR_INVALID_STATE)
        );
    }
}
