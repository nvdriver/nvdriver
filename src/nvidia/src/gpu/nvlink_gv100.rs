//! GV100 (Volta / Tesla V100-SXM2) NVLink 2.0 hardware bring-up, MINION Falcon boot,
//! per-link DLCMD initialization, TLC init, AN0 discovery token exchange, link training
//! (`OFF -> SAFE -> ACTIVE`), and HSHUB peer routing.
//!
//! Every register offset, bitmask, DLCMD opcode, and sequence is derived directly from
//! NVIDIA 580.178.04 (`nv-kernel.o_binary`) REA and verified against live Tesla V100-SXM2
//! hardware (`reports/stock-2gpu-nvlink-active.json`):
//! - MINION firmware bundle `0x1143968` (`_nv037963rm` -> `_nv005900rm` bit 3):
//!   - `0x114f3e0` (tag `0x23`): 8,448 B decoded ucode image
//!   - `0x114f3f8` (tag `0x18`): 44 B decoded 11-word layout header
//! - MINION PIO load (`_nv028393rm`), boot poll (`_nv038296rm`)
//! - MINION DLCMD send/wait (`_nv038318rm`, `_nv038230rm`, `dev_minion_ip.h`)
//! - NVLTLC init (`_nv038559rm`)
//! - DLPL state transitions (`_nv038586rm`, `_nv038499rm`, `_nv038183rm`)
//! - AN0 discovery token write/read (`_nv038387rm`, `_nv038383rm`)
//! - HSHUB peer routing (`_nv035877rm`, `0x1fbc00..0x1fbc08`)

use super::bar0_poll::{is_pri_fault_word, poll_until_checked};
use super::registers::RegisterIo;

/// Packed firmware descriptor for the GV100 MINION ucode image (bundle `0x1143968`, tag `0x23`).
pub const MINION_UCODE_DESC: u32 = 0x0114_f3e0;
/// Packed firmware descriptor for the GV100 MINION 11-word layout header (bundle `0x1143968`, tag `0x18`).
pub const MINION_HEADER_DESC: u32 = 0x0114_f3f8;

/// Number of NVLink 2.0 links on GV100.
pub const GV100_MAX_LINKS: usize = 6;
pub const GV100_LINK_MASK: u8 = 0x3f;

/// PTRIM NVLink PLL / refclk / UPHY clock-switch registers (`_nv021147rm`, `_nv020782rm`, `_nv020159rm`).
pub const PTOP_NVLINK_REFCLK_CFG: u32 = 0x0002_2424;
pub const PTRIM_SYS_NVLINK_PLL_CTRL: u32 = 0x0013_2410;
pub const PTRIM_SYS_NVLINK_LINK_CLK_BASE: u32 = 0x0013_2420;
pub const PTRIM_SYS_NVLINK_LINK_CLK_STRIDE: u32 = 0x10;
pub const PTRIM_SYS_NVLINK_UPHY_CFG: u32 = 0x0013_71c4;
pub const PTRIM_SYS_NVLINK_CLK_SW0: u32 = 0x0013_71c8;
pub const PTRIM_SYS_NVLINK_CLK_SW1: u32 = 0x0013_71cc;

/// `NV_PTOP_DEVICE_INFO(0..63)` (`_nv047218rm` IOCTRL discovery).
pub const PTOP_DEVICE_INFO_BASE: u32 = 0x0002_2700;
pub const PTOP_DEVICE_INFO_COUNT: u32 = 64;
pub const PTOP_DEVICE_TYPE_IOCTRL: u32 = 0x12;

/// IOCTRL discovery table device IDs (`_nv047224rm`, `ioctrlDiscover_GV100`).
pub const IOCTRL_DISCOVERY_DEVICE_IOCTRL: u32 = 0x01;
pub const IOCTRL_DISCOVERY_DEVICE_DLPL: u32 = 0x0b;
/// Offset of `NV_IOCTRL_DISABLE_RESET` (`0x00a0_0148`) from IOCTRL PRI base (`_nv038017rm`).
pub const IOCTRL_DISABLE_RESET_OFFSET: u32 = 0x0148;

/// IOCTRL / MIF / MINION init registers (`_nv038149rm`, `_nv038156rm`, `_nv038282rm`).
pub const IOCTRL_BASE: u32 = 0x00a0_0000;
pub const IOCTRL_RESET: u32 = 0x00a0_0140;
pub const IOCTRL_DEBUG_RESET: u32 = 0x00a0_0144;
pub const IOCTRL_DISABLE_RESET: u32 = 0x00a0_0148;
pub const IOCTRL_COMMON_CG: u32 = 0x00a0_0220;
pub const IOCTRL_LINK_CG_BASE: u32 = 0x00a0_0240;
pub const IOCTRL_LINK_CG_STRIDE: u32 = 0x14;
/// `NV_IOCTRL_...` PLL clock enable (`_nv037939rm`: `IOCTRL+0x800 |= 0x40` between
/// `INITPLL` and `TXCLKSWITCH_PLL`).
pub const IOCTRL_PLL_CLK_EN: u32 = 0x00a0_0800;
pub const MIF_BASE: u32 = 0x00a0_4000;
pub const MIF_INIT_REG: u32 = 0x00a0_44b0;
pub const MINION_INTR_STALL_EN: u32 = 0x00a0_6818;
pub const MINION_INTR_NONSTALL_EN: u32 = 0x00a0_681c;
pub const IOCTRL_RESET_ALL_LINKS: u32 = 0x0000_3f00;
pub const IOCTRL_DEBUG_RESET_ALL_LINKS: u32 = 0x8000_003f;

/// GV100 PLL master link IDs (`_nv038279rm`: `*(byte*)(link + 0xd24)` -> links 0, 2, 4).
/// `DLCMD_INITPLL (0x20)` MUST only be sent to PLL master links; sending it to slave
/// links (1, 3, 5) causes MINION to return FAULT (`0xc0000020`).
pub const GV100_PLL_MASTER_LINKS: [u8; 3] = [0, 2, 4];

/// MINION Falcon BAR0 registers.
pub const MINION_BASE: u32 = 0x00a0_6000;
const FLCN_IRQMSET: u32 = 0x010;
const FLCN_RM: u32 = 0x084;
const FLCN_CPUCTL: u32 = 0x100;
const FLCN_BOOTVEC: u32 = 0x104;
const FLCN_DMACTL: u32 = 0x10c;
const FLCN_IMEMC: u32 = 0x180;
const FLCN_IMEMD: u32 = 0x184;
const FLCN_IMEMT: u32 = 0x188;
const FLCN_DMEMC: u32 = 0x1c0;
const FLCN_DMEMD: u32 = 0x1c4;

pub const MINION_STATUS: u32 = 0x00a0_6830;
pub const MINION_STATUS_BOOT: u32 = 0x0000_0001;
pub const MINION_DL_CMD_BASE: u32 = 0x00a0_6900;
const DL_CMD_READY: u32 = 0x8000_0000;
const DL_CMD_FAULT: u32 = 0x4000_0000;

/// MINION DLCMD opcodes on GV100 (`_nv047367rm`, `_nv038279rm`, `_nv038544rm`, `_nv037898rm`, `_nv038309rm`, `_nv038499rm`).
pub const DLCMD_INITPHY: u32 = 0x01;
pub const DLCMD_INITLANEENABLE: u32 = 0x03;
pub const DLCMD_INITDLPL: u32 = 0x04;
pub const DLCMD_INITRXTERM: u32 = 0x05;
/// GV100 MINION link negotiation & equalization opcodes (`_nv038499rm` modes `0x13`/`0x14`/`0x16`).
pub const DLCMD_INITNEGOTIATE: u32 = 0x0d;
pub const DLCMD_INITOPTIMIZE: u32 = 0x0e;
pub const DLCMD_POST_INITOPTIMIZE: u32 = 0x0f;
/// GV100 TX clock switch to PLL (`_nv038544rm`, called between `INITPLL` and `INITPHY`).
pub const DLCMD_TXCLKSWITCH_PLL: u32 = 0x14;
/// GV100 25.78125 Gbps NVLink 2.0 PLL init (`_nv047367rm` + `nvrm_registry.h:1934-1941`:
/// `SPEED_25_78125G (8) -> 0x20`, `SPEED_20G (3) -> 0x21`, `SPEED_25_00000G (9) -> 0x26`).
pub const DLCMD_INITPLL: u32 = 0x20;

/// Per-link BAR0 bases (`link` in `0..6`, stride `0x8000`).
pub const DLPL_BASE: u32 = 0x00a1_0000;
/// Per-link NVLMIF register base (`0x00a1_4000 + link * 0x8000`, `_nv038151rm`).
pub const LINK_MIF_BASE: u32 = 0x00a1_4000;
/// Per-link NVLTLC register base (`0x00a1_6000 + link * 0x8000`; `0x00a1_4000` is MIF).
/// Verified in GV100 IOCTRL discovery table (`0x00a16022`) and `b3-bar0.txt` (`0xa16c00 = 1`).
pub const TLC_BASE: u32 = 0x00a1_6000;
pub const LINK_STRIDE: u32 = 0x8000;

/// DLPL register offsets.
pub const DLPL_LINK_STATE: u32 = 0x0000;
/// `NV_PNVL_LINK_CONFIG` (`0xa000_0000` enables the link and clears link reset;
/// observed on stock `b3-bar0.txt` writes 24..34).
pub const DLPL_LINK_CONFIG: u32 = 0x0018;
pub const DLPL_CLK_CTRL: u32 = 0x001c;
pub const DLPL_LINK_CHANGE: u32 = 0x0040;
pub const DLPL_SUBLINK_CHANGE: u32 = 0x0044;
pub const DLPL_RXCAL_CTRL: u32 = 0x281c;
pub const DLPL_RXCAL_STATUS: u32 = 0x2838;
const DLPL_TX_AN0_CTRL: u32 = 0x2140;
const DLPL_TX_AN0_DATA0: u32 = 0x2150;
const DLPL_TX_AN0_DATA1: u32 = 0x2154;
const DLPL_RX_AN0_CTRL: u32 = 0x3140;
const DLPL_RX_AN0_DATA0: u32 = 0x3150;
const DLPL_RX_AN0_DATA1: u32 = 0x3154;
const DLPL_RX_AN0_RDATA0: u32 = 0x3158;
const DLPL_RX_AN0_RDATA1: u32 = 0x315c;

/// DLPL link states (`DLPL_LINK_STATE & 0xff`).
pub const LINK_STATE_INIT: u8 = 0x00;
pub const LINK_STATE_HWCFG: u8 = 0x01;
pub const LINK_STATE_SWCFG: u8 = 0x02; // SAFE
pub const LINK_STATE_ACTIVE: u8 = 0x03;

/// HSHUB peer routing registers (`_nv035877rm`, `_nv045547rm`, `_nv045423rm`).
pub const HSHUB_CONFIG0: u32 = 0x001f_bc00;
pub const HSHUB_CONFIG1: u32 = 0x001f_bc04;
pub const HSHUB_CONFIG2: u32 = 0x001f_bc08;
pub const HSHUB_CONFIG6: u32 = 0x001f_bc18;
pub const HSHUB_NUM_ACTIVE_LTCS: u32 = 0x001f_bc20;
pub const HSHUB_NUM_ACTIVE_LTCS2: u32 = 0x001f_bc24;
pub const FBHUB_NUM_ACTIVE_LTCS: u32 = 0x0010_0800;
pub const FBHUB_NUM_ACTIVE_LTCS2: u32 = 0x0010_0804;
pub const HSHUB_CONFIG0_ALL_PCIE: u32 = 0xffff_0000;

/// Boot-time GV100 NVLink masks separating physically discovered PTOP/IOCTRL links from
/// links that passed MINION/IOCTRL/DLPL initialization and are eligible for training.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv100NvlinkBootMasks {
    pub discovered_mask: u8,
    pub enabled_mask: u8,
}

/// Result of per-GPU MINION boot and link initialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinionBootReport {
    pub minion_booted: bool,
    pub minion_status: u32,
    /// `Some(mask)` when PTOP/IOCTRL discovery succeeded (including confirmed `Some(0)`),
    /// or `None` when the discovery scan faulted.
    pub discovered_mask: Option<u8>,
    pub dlcmd_ok_mask: u8,
    pub safe_mask: u8,
    pub diag_cmd0_pll: u32,
    pub diag_cmd0_phy: u32,
}

/// Resolves final physical `discovered_mask` and verified `enabled_mask` after
/// [`boot_minion_and_init_links`], trusting any verified scan (`Some(mask)`, including `Some(0)`)
/// and falling back to `initial_discovered` only when `rep.discovered_mask` is `None`.
pub const fn resolve_nvlink_boot_masks(
    initial_discovered: u8,
    rep: &MinionBootReport,
) -> Gv100NvlinkBootMasks {
    let phys = match rep.discovered_mask {
        Some(mask) => mask & GV100_LINK_MASK,
        None => initial_discovered & GV100_LINK_MASK,
    };
    let enabled = if rep.minion_booted {
        rep.dlcmd_ok_mask & phys
    } else {
        0
    };
    Gv100NvlinkBootMasks {
        discovered_mask: phys,
        enabled_mask: enabled,
    }
}

#[inline]
pub const fn dlpl_base(link: u8) -> u32 {
    DLPL_BASE + (link as u32) * LINK_STRIDE
}

#[inline]
pub const fn link_mif_base(link: u8) -> u32 {
    LINK_MIF_BASE + (link as u32) * LINK_STRIDE
}

#[inline]
pub const fn tlc_base(link: u8) -> u32 {
    TLC_BASE + (link as u32) * LINK_STRIDE
}

#[inline]
fn try_rd_valid<R: RegisterIo>(regs: &mut R, addr: u32) -> Option<u32> {
    regs.read32(addr).ok().filter(|&v| !is_pri_fault_word(v))
}

#[inline]
fn rd<R: RegisterIo>(regs: &mut R, addr: u32) -> u32 {
    regs.read32(addr).unwrap_or(0xffff_ffff)
}

#[inline]
fn wr<R: RegisterIo>(regs: &mut R, addr: u32, val: u32) {
    let _ = regs.write32(addr, val);
}

#[inline]
fn word_le(buf: &[u8], byte_off: usize) -> u32 {
    u32::from_le_bytes([
        buf[byte_off],
        buf[byte_off + 1],
        buf[byte_off + 2],
        buf[byte_off + 3],
    ])
}

/// Returns `true` when `word` read from `IOCTRL_BASE` (`0x00a0_0000`) indicates an active,
/// non-faulted NVLink IOCTRL block.
#[inline]
pub const fn ioctrl_present_word(word: u32) -> bool {
    word != 0 && !is_pri_fault_word(word)
}

/// Returns `true` if GV100 NVLink IOCTRL (`0x00a0_0000`) is present and out of reset.
pub fn has_nvlink_ioctrl<R: RegisterIo>(regs: &mut R) -> bool {
    ioctrl_present_word(rd(regs, IOCTRL_BASE))
}

/// Reads the current DLPL link state (`0=INIT, 1=HWCFG, 2=SWCFG/SAFE, 3=ACTIVE`).
pub fn link_state<R: RegisterIo>(regs: &mut R, link: u8) -> u8 {
    if usize::from(link) >= GV100_MAX_LINKS {
        return 0xff;
    }
    (rd(regs, dlpl_base(link) + DLPL_LINK_STATE) & 0xff) as u8
}

/// Starts a non-blocking TX/RX sublink transition to `SAFE` (`_nv038539rm` line 139:
/// `DLPL+0x44 = (rd & 0xffff_0f03) | 0x64`). Both ends must issue this before polling.
pub fn start_sublink_safe<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let reg = dlpl_base(link) + DLPL_SUBLINK_CHANGE;
    let cur = rd(regs, reg);
    wr(regs, reg, (cur & 0xffff_0f03) | 0x0000_0064);
}

/// Starts a non-blocking TX/RX sublink transition from `SAFE` to `HS` (`_nv038539rm` line 117:
/// `DLPL+0x44 = (rd & 0xffff_0f03) | 0x04`). Both ends must issue this before polling.
pub fn start_sublink_hs<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let reg = dlpl_base(link) + DLPL_SUBLINK_CHANGE;
    let cur = rd(regs, reg);
    wr(regs, reg, (cur & 0xffff_0f03) | 0x0000_0004);
}

/// Reads `DLPL + 0x44` (`SUBLINK_CHANGE`) status (`0=DONE, 1=BUSY, 2=FAULT`).
pub fn sublink_change_status<R: RegisterIo>(regs: &mut R, link: u8) -> u32 {
    if usize::from(link) >= GV100_MAX_LINKS {
        return 0;
    }
    rd(regs, dlpl_base(link) + DLPL_SUBLINK_CHANGE)
}

/// Requests `INIT -> SAFE (SWCFG)` (`0xf0014`) or `ACTIVE -> SAFE (SWCFG)` (`0xf0024`)
/// on `link` (`_nv038499rm` lines 184-200).
pub fn request_safe_state<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let st = link_state(regs, link);
    let change = if st == LINK_STATE_ACTIVE {
        0x000f_0024
    } else {
        0x000f_0014
    };
    let reg = dlpl_base(link) + DLPL_LINK_CHANGE;
    let cur = rd(regs, reg);
    wr(regs, reg, (cur & 0xffff_ff03) | change);
}

/// Requests `SAFE -> ACTIVE` on `link` (`_nv038499rm` line 126).
pub fn request_active_state<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let reg = dlpl_base(link) + DLPL_LINK_CHANGE;
    let cur = rd(regs, reg);
    wr(regs, reg, (cur & 0xffff_ff03) | 0x000f_0034);
}

/// Requests `ACTIVE -> SAFE` on `link` (`_nv038499rm` line 199).
pub fn request_active_to_safe<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let reg = dlpl_base(link) + DLPL_LINK_CHANGE;
    let cur = rd(regs, reg);
    wr(regs, reg, (cur & 0xffff_ff03) | 0x000f_0024);
}

/// Polls until `link_state(regs, link) == target` or `timeout_ms` elapses.
pub fn wait_link_state<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link: u8,
    target: u8,
    timeout_ms: u32,
    delay_us: D,
) -> bool {
    let iters = timeout_ms.saturating_mul(10).max(1).saturating_add(1);
    poll_until_checked(
        iters,
        100,
        || Ok(u32::from(link_state(regs, link))),
        |v| v == u32::from(target),
        delay_us,
    )
    .is_ok()
}

/// Sends one MINION DLCMD to `link` and waits for `READY` (`_nv038318rm`, `_nv038230rm`).
pub fn send_dlcmd<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link: u8,
    cmd: u32,
    mut delay_us: D,
) -> bool {
    if usize::from(link) >= GV100_MAX_LINKS {
        return false;
    }
    let reg = MINION_DL_CMD_BASE + (link as u32) * 4;
    // Wait for prior command to complete (bit 31 = READY).
    if poll_until_checked(
        5000,
        10,
        || Ok(rd(regs, reg)),
        |v| (v & DL_CMD_READY) != 0,
        &mut delay_us,
    )
    .is_err()
    {
        return false;
    }
    // Issue command (bit 30 clears any prior fault bit, low byte is opcode).
    wr(regs, reg, (cmd & 0xff) | DL_CMD_FAULT);
    // Poll until READY is set again.
    poll_until_checked(
        10_000,
        10,
        || Ok(rd(regs, reg)),
        |v| (v & DL_CMD_READY) != 0,
        delay_us,
    )
    .is_ok_and(|v| (v & DL_CMD_FAULT) == 0)
}

/// Exact GV100 GPU-to-GPU NVLTLC reginit table (`_nv047373rm` / `_nv047567rm` at `0xfdd220`,
/// `device=1 (GPU)`, `block=6 (TLC)`, 32 pairs). Applied BEFORE `BUFFER_READY = 1` in `_nv038166rm`.
const GV100_TLC_GPU_REGINIT: [(u32, u32); 32] = [
    (0x0300, 0x0080_0040),
    (0x0304, 0x0000_0000),
    (0x0308, 0x0000_0000),
    (0x030c, 0x0000_0000),
    (0x0310, 0x0000_0000),
    (0x0314, 0x0080_0040),
    (0x0318, 0x0000_0000),
    (0x031c, 0x0000_0000),
    (0x0200, 0x007f_003f),
    (0x0204, 0x007f_003f),
    (0x0208, 0x007f_003f),
    (0x020c, 0x007f_003f),
    (0x0210, 0x007f_003f),
    (0x0214, 0x00ff_007f),
    (0x0218, 0x00ff_007f),
    (0x021c, 0x00ff_007f),
    (0x0b00, 0x0100_00c0),
    (0x0b04, 0x0000_0000),
    (0x0b08, 0x0000_0000),
    (0x0b0c, 0x0000_0000),
    (0x0b10, 0x0000_0000),
    (0x0b14, 0x0100_00c0),
    (0x0b18, 0x0000_0000),
    (0x0b1c, 0x0000_0000),
    (0x0a00, 0x00ff_00bf),
    (0x0a04, 0x00ff_00bf),
    (0x0a08, 0x00ff_00bf),
    (0x0a0c, 0x00ff_00bf),
    (0x0a10, 0x00ff_00bf),
    (0x0a14, 0x01ff_017f),
    (0x0a18, 0x01ff_017f),
    (0x0a1c, 0x01ff_017f),
];

/// Issues a non-blocking MINION DLCMD to `link` (for simultaneous two-ended link negotiation
/// such as `DLCMD_INITNEGOTIATE`/`DLCMD_INITOPTIMIZE`/`DLCMD_POST_INITOPTIMIZE`).
pub fn start_dlcmd<R: RegisterIo>(regs: &mut R, link: u8, cmd: u32) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let reg = MINION_DL_CMD_BASE + (link as u32) * 4;
    wr(regs, reg, (cmd & 0xff) | DL_CMD_FAULT);
}

/// Returns `true` when `link`'s MINION DLCMD register reports `READY` (bit 31).
pub fn dlcmd_is_ready<R: RegisterIo>(regs: &mut R, link: u8) -> bool {
    if usize::from(link) >= GV100_MAX_LINKS {
        return true;
    }
    let reg = MINION_DL_CMD_BASE + (link as u32) * 4;
    (rd(regs, reg) & DL_CMD_READY) != 0
}

/// Initializes per-link NVLMIF credits and RX/TX `BUFFER_READY` on `link`
/// (`_nv038151rm` / `ioctrlInitializeMif_GV100` at `0x6958b00` + `_nv037932rm` at `0x6958ca0`).
/// MIF bridges HSHUB to NVLTLC; without `+0xdfc=1` and `+0xa7c=1`, `FBFLUSH`
/// stalls permanently once `HSHUB_CONFIG0` routes a peer over NVLink, and without
/// `_nv037932rm` (`+0xe08=0x18`, `+0xa8c=0x3`) MIF stays at 4 credits instead of 24.
pub fn init_mif<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let base = link_mif_base(link);
    wr(regs, base + 0x0e0c, 0x0000_0018);
    wr(regs, base + 0x0e04, 0x0000_0018);
    wr(regs, base + 0x0e08, 0x0000_0018);
    wr(regs, base + 0x0a90, 0x0000_0003);
    wr(regs, base + 0x0a88, 0x0000_0003);
    wr(regs, base + 0x0a8c, 0x0000_0003);
    wr(regs, base + 0x0dfc, 0x0000_0001);
    wr(regs, base + 0x0a7c, 0x0000_0001);
}

/// Initializes NVLTLC TX/RX credits, error masks, and `BUFFER_READY` on `link`
/// (`_nv038166rm`: `_nv047567rm` reginit -> error masks -> `BUFFER_READY` -> `_nv038559rm`).
pub fn init_tlc<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let base = tlc_base(link);
    // 1. Exact `_nv047567rm` (`OBJNVLINK+0x308`) GV100 GPU-to-GPU TLC credit/buffer reginit.
    for &(off, val) in &GV100_TLC_GPU_REGINIT {
        wr(regs, base + off, val);
    }
    // 2. Exact `_nv038166rm` (`ioctrlInitializeTlc_GV100`) + stock GV100 TLC/DLPL diff:
    // error log/contain enable, RX/TX `BUFFER_READY = 1` (`+0xc00`, `+0x400`),
    // LPWR disabled (`+0x430`/`+0xc30 = 0x28`), and TLC/DLPL prod values from `b3-bar0.txt`.
    wr(regs, base + 0x0f0c, 0x00fe_fff7);
    wr(regs, base + 0x0f24, 0x003f_ffff);
    wr(regs, base + 0x0f04, 0x00fe_ffff);
    wr(regs, base + 0x0f1c, 0x003f_ffff);
    wr(regs, base + 0x070c, 0x0057_ffff);
    wr(regs, base + 0x0704, 0x03df_ffff);
    wr(regs, base + 0x0c00, 0x0000_0001);
    wr(regs, base + 0x0400, 0x0000_0001);
    wr(regs, base + 0x0430, 0x0000_0028);
    wr(regs, base + 0x0c30, 0x0000_0028);
    wr(regs, base + 0x0494, 0x0000_0344);
    wr(regs, base + 0x0c94, 0x0000_0344);
    wr(regs, base + 0x0490, 0x0000_0001);
    wr(regs, base + 0x0c90, 0x0000_0001);
    // Exact `_nv038141rm` (`DLPL+0x2008 = 0x7f28`) + stock `DLPL+0x58` / `DLPL+0x3284`.
    let dlpl = dlpl_base(link);
    let d2008 = rd(regs, dlpl + 0x2008);
    wr(regs, dlpl + 0x2008, (d2008 & 0xffff_0000) | 0x7f28);
    wr(regs, dlpl + 0x0058, 0x1011_0134);
    wr(regs, dlpl + 0x3284, 0x0602_0602);
}

/// Enables IOCTRL PLL clock output (`_nv037939rm`: `IOCTRL+0x800 |= 0x40`), called by
/// `_nv038279rm` between `INITPLL` (0x21) and `TXCLKSWITCH_PLL` (0x14).
pub fn enable_ioctrl_pll_clk<R: RegisterIo>(regs: &mut R) {
    let cur = rd(regs, IOCTRL_PLL_CLK_EN);
    wr(regs, IOCTRL_PLL_CLK_EN, cur | 0x40);
}

/// Pre-MINION IOCTRL & MIF initialization (`_nv038149rm` + `_nv038156rm`) restricted to
/// links present in `link_mask` (`bits [5:0]`), called before MINION Falcon boot (`_nv038296rm`).
/// Does nothing when `link_mask` has no valid GV100 link bits set.
pub fn init_ioctrl_pre_minion_masked<R: RegisterIo>(regs: &mut R, link_mask: u8) {
    let mask = link_mask & GV100_LINK_MASK;
    if mask == 0 {
        return;
    }
    for link in 0..(GV100_MAX_LINKS as u32) {
        if (mask & (1u8 << link)) == 0 {
            continue;
        }
        let reg = IOCTRL_LINK_CG_BASE + link * IOCTRL_LINK_CG_STRIDE;
        let cur = rd(regs, reg);
        wr(regs, reg, cur | 0xf);
    }
    let cg = rd(regs, IOCTRL_COMMON_CG);
    wr(regs, IOCTRL_COMMON_CG, cg | 0xf);
    wr(regs, MIF_INIT_REG, 0x3);
}

/// Pre-MINION IOCTRL & MIF initialization (`_nv038149rm` + `_nv038156rm`) for all 6 links.
pub fn init_ioctrl_pre_minion<R: RegisterIo>(regs: &mut R) {
    init_ioctrl_pre_minion_masked(regs, GV100_LINK_MASK);
}

/// Enables GV100 NVLink PLL reference clocks (`_nv021147rm` / `clkNvlinkInitPll_GV100`) and
/// switches/polls link clocks ONLY for links present in `link_mask` (`bits [5:0]`):
/// 1. `0x132410 |= 0x1000`
/// 2. `0x022424`: preserve existing PLL bits in `[2:0]` and `[12:10]`, OR in only the PLL
///    pairs needed by `link_mask`, clear bit 13, and set bit 4 (`| 0x10`)
/// 3. For enabled links: `0x132420 + link*0x10 &= !1`
/// 4. Poll `(rd(0x132424 + link*0x10) & 0x20) == 0` for enabled links (up to 30 ms).
///
/// Returns `true` when all selected link clocks switched cleanly, or `false` if any
/// required BAR0 read/write faulted or a link clock status poll timed out.
#[must_use]
pub fn enable_nvlink_refclk_masked<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link_mask: u8,
    mut delay_us: D,
) -> bool {
    let mask = link_mask & GV100_LINK_MASK;
    if mask == 0 {
        return true;
    }
    let Some(ctrl) = try_rd_valid(regs, PTRIM_SYS_NVLINK_PLL_CTRL) else {
        return false;
    };
    let Some(refclk) = try_rd_valid(regs, PTOP_NVLINK_REFCLK_CFG) else {
        return false;
    };
    if regs
        .write32(PTRIM_SYS_NVLINK_PLL_CTRL, ctrl | 0x0000_1000)
        .is_err()
    {
        return false;
    }

    // Stock `_nv021147rm` (`clkNvlinkInitPll_GV100`): OR only the active PLL master pairs
    // into `[2:0]` and `[12:10]` (preserving existing bits), clear bit 13, set bit 4.
    let pll_bits = gv100_pll_bits(mask);
    let lo = (refclk & 0x7) | pll_bits;
    let hi = ((refclk >> 10) & 0x7) | pll_bits;
    if regs
        .write32(
            PTOP_NVLINK_REFCLK_CFG,
            (refclk & 0xffff_c3f8) | lo | (hi << 10) | 0x0000_0010,
        )
        .is_err()
    {
        return false;
    }
    let Some(ctrl_after) = try_rd_valid(regs, PTRIM_SYS_NVLINK_PLL_CTRL) else {
        return false;
    };
    if (ctrl_after & 0x0000_1000) == 0 {
        return false;
    }
    let Some(refclk_after) = try_rd_valid(regs, PTOP_NVLINK_REFCLK_CFG) else {
        return false;
    };
    let req_refclk_bits = pll_bits | (pll_bits << 10) | 0x0000_0010;
    if (refclk_after & req_refclk_bits) != req_refclk_bits || (refclk_after & (1 << 13)) != 0 {
        return false;
    }

    for link in 0..(GV100_MAX_LINKS as u32) {
        if (mask & (1u8 << link)) == 0 {
            continue;
        }
        let reg = PTRIM_SYS_NVLINK_LINK_CLK_BASE + link * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE;
        let Some(cur) = try_rd_valid(regs, reg) else {
            return false;
        };
        if regs.write32(reg, cur & !1u32).is_err() {
            return false;
        }
        let Some(after) = try_rd_valid(regs, reg) else {
            return false;
        };
        if (after & 1u32) != 0 {
            return false;
        }
    }

    let mut pending = u32::from(mask);
    for _ in 0..300u32 {
        for link in 0..(GV100_MAX_LINKS as u32) {
            if (pending & (1 << link)) != 0 {
                let reg = PTRIM_SYS_NVLINK_LINK_CLK_BASE + link * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE;
                let sts_reg = reg + 4;
                if let (Some(clk), Some(sts)) =
                    (try_rd_valid(regs, reg), try_rd_valid(regs, sts_reg))
                {
                    if (clk & 1u32) == 0 && (sts & 0x20) == 0 {
                        pending &= !(1 << link);
                    }
                }
            }
        }
        if pending == 0 {
            break;
        }
        delay_us(100);
    }
    pending == 0
}

/// Enables GV100 NVLink PLL reference clocks across all 6 links.
#[must_use]
pub fn enable_nvlink_refclk<R: RegisterIo, D: FnMut(u32)>(regs: &mut R, delay_us: D) -> bool {
    enable_nvlink_refclk_masked(regs, GV100_LINK_MASK, delay_us)
}

fn init_ioctrl_and_links_post_boot<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    mask: u8,
    mut delay_us: D,
) -> bool {
    let mask32 = u32::from(mask);
    wr(regs, MINION_INTR_NONSTALL_EN, 0x0);
    wr(regs, MINION_INTR_STALL_EN, 0xf);

    // 1. PTRIM NVLink clock switch & UPHY cfg (`_nv020159rm`, `_nv020782rm`).
    for &sw_reg in &[PTRIM_SYS_NVLINK_CLK_SW0, PTRIM_SYS_NVLINK_CLK_SW1] {
        let v = rd(regs, sw_reg);
        if (v & 0x1003_0003) != 0 {
            wr(regs, sw_reg, v & 0xeffc_fffc);
        }
    }
    let cfg = rd(regs, PTRIM_SYS_NVLINK_UPHY_CFG);
    wr(regs, PTRIM_SYS_NVLINK_UPHY_CFG, cfg | 0x0003_0000);
    let cfg2 = rd(regs, PTRIM_SYS_NVLINK_UPHY_CFG);
    wr(regs, PTRIM_SYS_NVLINK_UPHY_CFG, cfg2 & 0xffff_fffc);

    // 2. Clear IOCTRL+0x148 reset-disable bits 16..21 for enabled links (`_nv038504rm`).
    let Some(dis) = try_rd_valid(regs, IOCTRL_DISABLE_RESET) else {
        return false;
    };
    wr(regs, IOCTRL_DISABLE_RESET, dis & !(mask32 << 16));

    // 3. Ensure common reset (bit 31) is deasserted, then pulse per-link reset
    //    in IOCTRL+0x144 for enabled links only (`_nv038431rm`). Fail before writing
    //    if any source read faults so a `0xffff_ffff` read never releases unselected links.
    let Some(dbg_cur) = try_rd_valid(regs, IOCTRL_DEBUG_RESET) else {
        return false;
    };
    let dbg_base = dbg_cur | 0x8000_0000 | mask32;
    wr(regs, IOCTRL_DEBUG_RESET, dbg_base);
    delay_us(20);
    for link in 0..(GV100_MAX_LINKS as u8) {
        if (mask & (1u8 << link)) == 0 {
            continue;
        }
        let bit = 1u32 << link;
        let Some(cur) = try_rd_valid(regs, IOCTRL_DEBUG_RESET) else {
            return false;
        };
        if (cur & (0x8000_0000 | bit)) != (0x8000_0000 | bit) {
            return false;
        }
        wr(regs, IOCTRL_DEBUG_RESET, cur & !bit);
        delay_us(20);
        let Some(cur2) = try_rd_valid(regs, IOCTRL_DEBUG_RESET) else {
            return false;
        };
        if (cur2 & bit) != 0 {
            return false;
        }
        wr(regs, IOCTRL_DEBUG_RESET, cur2 | bit);
        delay_us(20);
    }

    // 4. Deassert link resets in IOCTRL+0x140 bits 8..13 (`_nv038406rm` / `ioctrlRemoveLinkReset_GV100`):
    //    include each enabled link AND its PLL master link so odd-only masks can still run
    //    `DLCMD_INITPLL` on the master. Enable `DLPL+0x18` bit 31 (`_nv038145rm`) for enabled links only.
    let reset_mask = u32::from(mask | gv100_pll_master_mask(mask));
    let Some(rst) = try_rd_valid(regs, IOCTRL_RESET) else {
        return false;
    };
    wr(regs, IOCTRL_RESET, rst | (reset_mask << 8));
    delay_us(20);
    for link in 0..(GV100_MAX_LINKS as u8) {
        if (mask & (1u8 << link)) == 0 {
            continue;
        }
        let reg = dlpl_base(link) + DLPL_LINK_CONFIG;
        if let Some(cur) = try_rd_valid(regs, reg) {
            wr(regs, reg, cur | 0x8000_0000);
        }
    }
    true
}

/// Releases GV100 NVLink UPHY clock gates, pulses per-link IOCTRL resets, enables IOCTRL
/// link resets, and sets `DLPL_LINK_CONFIG` bit 31 (`0x8000_0000`) ONLY for links present
/// in `link_mask` (`bits [5:0]`).
/// Matches stock 580.178.04 `_nv038282rm` + `_nv020159rm` + `_nv020782rm` +
/// `_nv021147rm` + `_nv038504rm` + `_nv038431rm` + `_nv038406rm` + `_nv038145rm`.
pub fn init_ioctrl_and_links_masked<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link_mask: u8,
    delay_us: D,
) {
    let mask = link_mask & GV100_LINK_MASK;
    if mask == 0 {
        return;
    }
    init_ioctrl_pre_minion_masked(regs, mask);
    let _ = init_ioctrl_and_links_post_boot(regs, mask, delay_us);
}

/// Releases GV100 NVLink UPHY clock gates, IOCTRL resets, and DLPL enables across all 6 links.
pub fn init_ioctrl_and_links<R: RegisterIo, D: FnMut(u32)>(regs: &mut R, delay_us: D) {
    init_ioctrl_and_links_masked(regs, GV100_LINK_MASK, delay_us);
}

fn boot_minion_with_discovered_mask<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    header: &[u8],
    ucode: &[u8],
    mut delay_us: D,
) -> (bool, u32, Option<u8>, bool) {
    let link_mask = match gv100_try_discovered_nvlink_mask_with_retry(regs) {
        Some(mask) if mask != 0 => mask & GV100_LINK_MASK,
        Some(_) => return (false, 0, Some(0), false),
        None => return (false, 0, None, false),
    };

    // Exact `_nv047698rm` order: IOCTRL clock-gating (`_nv038149rm`) and MIF (`_nv038156rm`)
    // before MINION Falcon boot (`_nv038296rm`).
    init_ioctrl_pre_minion_masked(regs, link_mask);

    let st = rd(regs, MINION_STATUS);
    if (st & 0xff) == MINION_STATUS_BOOT {
        let post_ok = init_ioctrl_and_links_post_boot(regs, link_mask, &mut delay_us);
        return (true, st, Some(link_mask), post_ok);
    }
    if header.len() < 44 {
        return (false, st, Some(link_mask), false);
    }
    // Header layout (11 u32 words, verified on GV100 0x114f3f8):
    // [0] non-sec IMEM offset (0x0), [1] non-sec IMEM size (0x1800)
    // [2] DMEM offset (0x1c00),      [3] DMEM size (0x400)
    // [5] sec IMEM offset (0x1800),  [6] sec IMEM size (0x400)
    let imem_ns_off = word_le(header, 0) as usize;
    let imem_ns_size = word_le(header, 4) as usize;
    let dmem_off = word_le(header, 8) as usize;
    let dmem_size = word_le(header, 12) as usize;
    let imem_sec_off = word_le(header, 20) as usize;
    let imem_sec_size = word_le(header, 24) as usize;

    if imem_ns_off.saturating_add(imem_ns_size) > ucode.len()
        || imem_sec_off.saturating_add(imem_sec_size) > ucode.len()
        || dmem_off.saturating_add(dmem_size) > ucode.len()
    {
        return (false, st, Some(link_mask), false);
    }

    // 1. Load non-secure IMEM starting at offset 0 (AINCW = bit 24).
    wr(regs, MINION_BASE + FLCN_IMEMC, 0x0100_0000);
    let mut off = 0usize;
    while off + 4 <= imem_ns_size {
        if (off & 0xff) == 0 {
            wr(regs, MINION_BASE + FLCN_IMEMT, (off >> 8) as u32);
        }
        wr(
            regs,
            MINION_BASE + FLCN_IMEMD,
            word_le(ucode, imem_ns_off + off),
        );
        off += 4;
    }

    // 2. Load secure IMEM starting at `imem_ns_size` (AINCW = bit 24, SECURE = bit 28).
    let sec_dst = imem_ns_size as u32;
    wr(
        regs,
        MINION_BASE + FLCN_IMEMC,
        0x0100_0000 | 0x1000_0000 | (sec_dst & 0x00ff_ffff),
    );
    let mut off = 0usize;
    while off + 4 <= imem_sec_size {
        if (off & 0xff) == 0 {
            wr(
                regs,
                MINION_BASE + FLCN_IMEMT,
                ((imem_ns_size + off) >> 8) as u32,
            );
        }
        wr(
            regs,
            MINION_BASE + FLCN_IMEMD,
            word_le(ucode, imem_sec_off + off),
        );
        off += 4;
    }

    // 3. Load DMEM starting at offset 0 (AINCW = bit 24).
    wr(regs, MINION_BASE + FLCN_DMEMC, 0x0100_0000);
    let mut off = 0usize;
    while off + 4 <= dmem_size {
        wr(
            regs,
            MINION_BASE + FLCN_DMEMD,
            word_le(ucode, dmem_off + off),
        );
        off += 4;
    }

    // 4. Write NV_PMC_BOOT_0 to NV_PFALCON_FALCON_RM (+0x84) and enable Falcon IRQ mask
    //    (+0x10 = 0xf2) BEFORE starting MINION (`_nv028391rm` / `kflcnSetupHal`): MINION
    //    caches `FALCON_RM` at boot time to identify GV100 (`0x140000a1`) for UPHY/PLL ops.
    let pmc_boot0 = rd(regs, 0x0000_0000);
    wr(regs, MINION_BASE + FLCN_RM, pmc_boot0);
    wr(regs, MINION_BASE + FLCN_IRQMSET, 0xf2);
    wr(regs, MINION_BASE + FLCN_DMACTL, 0);
    wr(regs, MINION_BASE + FLCN_BOOTVEC, 0);
    wr(regs, MINION_BASE + FLCN_CPUCTL, 0x2);

    // 5. Poll MINION_STATUS (0xa06830) for BOOT (low byte == 1), up to 100 ms.
    let mut last_st = 0u32;
    if poll_until_checked(
        1000,
        100,
        || {
            last_st = rd(regs, MINION_STATUS);
            Ok(last_st)
        },
        |v| (v & 0xff) == MINION_STATUS_BOOT,
        &mut delay_us,
    )
    .is_ok()
    {
        let post_ok = init_ioctrl_and_links_post_boot(regs, link_mask, &mut delay_us);
        return (true, last_st, Some(link_mask), post_ok);
    }
    (false, last_st, Some(link_mask), false)
}

/// PIO-loads MINION IMEM (non-secure + secure) and DMEM from the unpacked 11-word header
/// (`0x114f3f8`) and ucode image (`0x114f3e0`), starts the Falcon CPU, and polls
/// `MINION_STATUS (0xa06830) & 0xff == 1` (`_nv028393rm`, `_nv038296rm`).
pub fn boot_minion<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    header: &[u8],
    ucode: &[u8],
    delay_us: D,
) -> (bool, u32) {
    let (booted, status, _, _) = boot_minion_with_discovered_mask(regs, header, ucode, delay_us);
    (booted, status)
}

/// Triggers GV100 RX calibration on `link` (`_nv038447rm`: `DLPL + 0x281c |= 1`).
pub fn start_rxcal<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let reg = dlpl_base(link) + DLPL_RXCAL_CTRL;
    let cur = rd(regs, reg);
    wr(regs, reg, cur | 1);
}

/// Polls GV100 RX calibration completion (`_nv038447rm`: `DLPL + 0x2838 & 4 != 0`).
pub fn wait_rxcal_done<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link: u8,
    timeout_ms: u32,
    delay_us: D,
) -> bool {
    if usize::from(link) >= GV100_MAX_LINKS {
        return false;
    }
    let reg = dlpl_base(link) + DLPL_RXCAL_STATUS;
    let iters = timeout_ms.saturating_mul(10).max(1).saturating_add(1);
    poll_until_checked(
        iters,
        100,
        || Ok(rd(regs, reg)),
        |v| (v & 0x4) != 0,
        delay_us,
    )
    .is_ok()
}

/// Verifies that IOCTRL resets (`IOCTRL_DISABLE_RESET`, `IOCTRL_DEBUG_RESET`, `IOCTRL_RESET`
/// including each link's PLL master) and `DLPL_LINK_CONFIG` bit 31 (`0x8000_0000`) read back
/// enabled for each discovered link in `mask`. Does not require `SWCFG`.
fn verify_initialized_links<R: RegisterIo>(regs: &mut R, mask: u8) -> u8 {
    let dis = rd(regs, IOCTRL_DISABLE_RESET);
    let dbg = rd(regs, IOCTRL_DEBUG_RESET);
    let rst = rd(regs, IOCTRL_RESET);
    if is_pri_fault_word(dis)
        || is_pri_fault_word(dbg)
        || is_pri_fault_word(rst)
        || (dbg & 0x8000_0000) == 0
    {
        return 0;
    }
    let mut ready = 0u8;
    for link in 0..(GV100_MAX_LINKS as u8) {
        if (mask & (1u8 << link)) == 0 {
            continue;
        }
        let bit = 1u32 << link;
        let master_bit = 1u32 << (link & !1u8);
        if (dis & (bit << 16)) != 0
            || (dbg & bit) == 0
            || (rst & ((bit | master_bit) << 8)) != ((bit | master_bit) << 8)
        {
            continue;
        }
        let cfg = rd(regs, dlpl_base(link) + DLPL_LINK_CONFIG);
        if !is_pri_fault_word(cfg) && (cfg & 0x8000_0000) != 0 {
            ready |= 1u8 << link;
        }
    }
    ready
}

/// Boots MINION on a GV100 GPU and enables all discovered (unfused) DLPL links
/// (`DLPL+0x18 |= 0x8000_0000`).
///
/// Per `nvlink_initialize.c` (`nvlink_core_init_links_from_off_to_swcfg`), the per-link
/// `INITRXTERM (5) -> INITPLL (0x20) -> INITPHY (1) -> RXCAL -> INITLANEENABLE (3) ->
/// INITDLPL (4) -> SWCFG (0xf0014)` sequence runs simultaneously across all ready GPUs
/// in `set_nvlink_ready_and_train`.
pub fn boot_minion_and_init_links<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    header: &[u8],
    ucode: &[u8],
    mut delay_us: D,
) -> MinionBootReport {
    let (booted, minion_status, link_mask, post_ok) =
        boot_minion_with_discovered_mask(regs, header, ucode, &mut delay_us);
    let discovered_mask = link_mask.map(|m| m & GV100_LINK_MASK);
    if !booted {
        return MinionBootReport {
            minion_booted: false,
            minion_status,
            discovered_mask,
            dlcmd_ok_mask: 0,
            safe_mask: 0,
            diag_cmd0_pll: 0,
            diag_cmd0_phy: 0,
        };
    }

    let ready_mask = if post_ok {
        verify_initialized_links(regs, discovered_mask.unwrap_or(0))
    } else {
        0
    };
    let diag_cmd0_pll = if ready_mask != 0 {
        let first_link = ready_mask
            .trailing_zeros()
            .min((GV100_MAX_LINKS - 1) as u32);
        rd(regs, MINION_DL_CMD_BASE + first_link * 4)
    } else {
        0
    };
    let mut safe_mask = 0u8;
    for link in 0..(GV100_MAX_LINKS as u8) {
        if (ready_mask & (1u8 << link)) != 0 && link_state(regs, link) == LINK_STATE_SWCFG {
            safe_mask |= 1u8 << link;
        }
    }

    MinionBootReport {
        minion_booted: true,
        minion_status,
        discovered_mask,
        dlcmd_ok_mask: ready_mask,
        safe_mask,
        diag_cmd0_pll,
        diag_cmd0_phy: diag_cmd0_pll,
    }
}

/// Writes a 64-bit AN0 discovery token to `link`'s TX queue (`_nv038387rm`).
pub fn write_discovery_token<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link: u8,
    token: u64,
    delay_us: D,
) -> bool {
    if usize::from(link) >= GV100_MAX_LINKS {
        return false;
    }
    let base = dlpl_base(link);
    let ctrl = rd(regs, base + DLPL_TX_AN0_CTRL);
    if (ctrl & 0x8) == 0 {
        return false;
    }
    wr(regs, base + DLPL_TX_AN0_DATA0, token as u32);
    wr(regs, base + DLPL_TX_AN0_DATA1, (token >> 32) as u32);
    wr(
        regs,
        base + DLPL_TX_AN0_CTRL,
        (ctrl & 0xffff_80f8) | 0x0100_0102,
    );
    // `_nv038387rm` polls until bit 24 (`0x0100_0000` = DONE) is SET.
    poll_until_checked(
        1000,
        10,
        || Ok(rd(regs, base + DLPL_TX_AN0_CTRL)),
        |v| (v & 0x0100_0000) != 0,
        delay_us,
    )
    .is_ok()
}

/// Reads and clears a 64-bit AN0 discovery token from `link`'s RX queue (`_nv038383rm`).
pub fn read_discovery_token<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link: u8,
    mut delay_us: D,
) -> Option<u64> {
    if usize::from(link) >= GV100_MAX_LINKS {
        return None;
    }
    let base = dlpl_base(link);
    let ctrl = rd(regs, base + DLPL_RX_AN0_CTRL);
    if (ctrl & 0x8) == 0 {
        return None;
    }
    wr(
        regs,
        base + DLPL_RX_AN0_CTRL,
        (ctrl & 0xff80_fff8) | 0x0101_0001,
    );
    // `_nv038383rm` polls until bit 24 (`0x0100_0000` = DONE) is SET.
    if poll_until_checked(
        1000,
        10,
        || Ok(rd(regs, base + DLPL_RX_AN0_CTRL)),
        |v| (v & 0x0100_0000) != 0,
        &mut delay_us,
    )
    .is_err()
    {
        return None;
    }
    let lo = rd(regs, base + DLPL_RX_AN0_RDATA0);
    let hi = rd(regs, base + DLPL_RX_AN0_RDATA1);
    let token = (u64::from(hi) << 32) | u64::from(lo);
    // Clear RX AN0 packet buffer (matching `_nv038383rm`).
    let ctrl2 = rd(regs, base + DLPL_RX_AN0_CTRL);
    if (ctrl2 & 0x8) != 0 {
        wr(regs, base + DLPL_RX_AN0_DATA0, 0);
        wr(regs, base + DLPL_RX_AN0_DATA1, 0);
        wr(
            regs,
            base + DLPL_RX_AN0_CTRL,
            (ctrl2 & 0xffff_80f8) | 0x0100_0102,
        );
        let _ = poll_until_checked(
            1000,
            10,
            || Ok(rd(regs, base + DLPL_RX_AN0_CTRL)),
            |v| (v & 0x0100_0000) != 0,
            delay_us,
        );
    }
    if token == 0 {
        None
    } else {
        Some(token)
    }
}

/// Programs HSHUB (`0x1fbc00..0x1fbc08`) so `peer_id` (`0..7`) routes over NVLink
/// using the 6-bit `link_mask` (`_nv035877rm`). Returns readback `(cfg0, cfg1, cfg2)`.
pub fn program_hshub_peer<R: RegisterIo>(
    regs: &mut R,
    peer_id: u8,
    link_mask: u8,
) -> (u32, u32, u32) {
    if peer_id >= 8 {
        return (
            rd(regs, HSHUB_CONFIG0),
            rd(regs, HSHUB_CONFIG1),
            rd(regs, HSHUB_CONFIG2),
        );
    }
    let mask = u32::from(link_mask & GV100_LINK_MASK);
    let (Some(mut cfg0), Some(mut cfg1), Some(mut cfg2)) = (
        try_rd_valid(regs, HSHUB_CONFIG0),
        try_rd_valid(regs, HSHUB_CONFIG1),
        try_rd_valid(regs, HSHUB_CONFIG2),
    ) else {
        return (
            rd(regs, HSHUB_CONFIG0),
            rd(regs, HSHUB_CONFIG1),
            rd(regs, HSHUB_CONFIG2),
        );
    };
    // Bit (16 + peer_id) == 0 routes `peer_id` over NVLink (1 = PCIe).
    cfg0 &= !(1u32 << (16 + u32::from(peer_id)));
    if peer_id < 4 {
        let shift = u32::from(peer_id) * 8;
        cfg1 = (cfg1 & !(0xffu32 << shift)) | (mask << shift);
    } else {
        let shift = u32::from(peer_id - 4) * 8;
        cfg2 = (cfg2 & !(0xffu32 << shift)) | (mask << shift);
    }
    wr(regs, HSHUB_CONFIG0, cfg0);
    wr(regs, HSHUB_CONFIG1, cfg1);
    wr(regs, HSHUB_CONFIG2, cfg2);
    (
        rd(regs, HSHUB_CONFIG0),
        rd(regs, HSHUB_CONFIG1),
        rd(regs, HSHUB_CONFIG2),
    )
}

/// Sets or clears `USE_NVLINK_PEER[peer_id]` (bit `16 + peer_id`) in
/// `NV_PFB_FBHUB_NUM_ACTIVE_LTCS (0x100800)` and mirrors it to
/// `NV_PFB_HSHUB_NUM_ACTIVE_LTCS (0x1fbc20)` (`_nv045547rm`, `_nv045423rm`).
/// Aborts without writing if the source read faults.
pub fn set_use_nvlink_peer<R: RegisterIo>(regs: &mut R, peer_id: u8, enable: bool) -> (u32, u32) {
    if peer_id >= 8 {
        return (
            rd(regs, FBHUB_NUM_ACTIVE_LTCS),
            rd(regs, HSHUB_NUM_ACTIVE_LTCS),
        );
    }
    let Some(mut fbhub) = try_rd_valid(regs, FBHUB_NUM_ACTIVE_LTCS) else {
        return (
            rd(regs, FBHUB_NUM_ACTIVE_LTCS),
            rd(regs, HSHUB_NUM_ACTIVE_LTCS),
        );
    };
    let bit = 1u32 << (16 + u32::from(peer_id));
    if enable {
        fbhub |= bit;
    } else {
        fbhub &= !bit;
    }
    wr(regs, FBHUB_NUM_ACTIVE_LTCS, fbhub);
    wr(regs, HSHUB_NUM_ACTIVE_LTCS, fbhub);
    if let Some(fbhub2) = try_rd_valid(regs, FBHUB_NUM_ACTIVE_LTCS2) {
        wr(regs, HSHUB_NUM_ACTIVE_LTCS2, fbhub2);
    }
    (
        rd(regs, FBHUB_NUM_ACTIVE_LTCS),
        rd(regs, HSHUB_NUM_ACTIVE_LTCS),
    )
}

/// Clears HSHUB NVLink routing for `peer_id` (`0..7`), restoring PCIe routing for that slot.
/// Uses checked reads so a faulted BAR0 read never writes `0xffff_ffff` into shared HSHUB/FBHUB
/// registers and corrupts unrelated NVLink peers.
pub fn clear_hshub_peer<R: RegisterIo>(regs: &mut R, peer_id: u8) {
    if peer_id >= 8 {
        return;
    }
    let (Some(mut cfg0), Some(mut cfg1), Some(mut cfg2), Some(_fbhub)) = (
        try_rd_valid(regs, HSHUB_CONFIG0),
        try_rd_valid(regs, HSHUB_CONFIG1),
        try_rd_valid(regs, HSHUB_CONFIG2),
        try_rd_valid(regs, FBHUB_NUM_ACTIVE_LTCS),
    ) else {
        return;
    };
    let _ = set_use_nvlink_peer(regs, peer_id, false);
    cfg0 |= 1u32 << (16 + u32::from(peer_id));
    if peer_id < 4 {
        let shift = u32::from(peer_id) * 8;
        cfg1 &= !(0xffu32 << shift);
    } else {
        let shift = u32::from(peer_id - 4) * 8;
        cfg2 &= !(0xffu32 << shift);
    }
    wr(regs, HSHUB_CONFIG0, cfg0);
    wr(regs, HSHUB_CONFIG1, cfg1);
    wr(regs, HSHUB_CONFIG2, cfg2);
}

/// Restores HSHUB to all-PCIe boot defaults (`0xffff0000`, `0`, `0`).
pub fn reset_hshub_defaults<R: RegisterIo>(regs: &mut R) {
    wr(regs, HSHUB_CONFIG0, HSHUB_CONFIG0_ALL_PCIE);
    wr(regs, HSHUB_CONFIG1, 0);
    wr(regs, HSHUB_CONFIG2, 0);
}

/// GV100 Copy Engine `NV_CE_GRCE_CONFIG(0..1)`, `NV_CE_PCE2LCE_CONFIG(0..8)`,
/// clock-gating prod (`0x104200`/`0x104204`), and per-PCE pipelined mode (`0x104414 + pce*0x80`).
pub const CE_GRCE_CONFIG_0: u32 = 0x0010_4034;
pub const CE_GRCE_CONFIG_1: u32 = 0x0010_4038;
pub const CE_PCE2LCE_CONFIG_BASE: u32 = 0x0010_4040;
pub const CE_GRCE_SHARED: u32 = 0x4000_0000;
pub const CE_LCE_OPT: u32 = 0x0010_4200;
pub const CE_PCE_OPT: u32 = 0x0010_4204;
pub const CE_PCE_PIPELINED_BASE: u32 = 0x0010_4414;
pub const CE_PCE_PIPELINED_STRIDE: u32 = 0x80;

/// GV100 NVLink PCE-to-LCE auto-config derived from `580.178.04` `_nv039739rm` (`DAT_00f8f4a0`
/// entry 13, verified against `b3-bar0.txt` and `GV100_CE_CAPS` `presentMask = 0xff`), plus
/// bonding the otherwise-unassigned 9th physical copy engine (`PCE 8`) onto `LCE 3`:
/// - PCE 0 -> LCE 2 (PCIe Sysmem Read)
/// - PCE 1 + PCE 8 -> LCE 3 (2 PCEs bonded so `cudaMemcpyPeerAsync` on LCE 3 saturates NV2 48.5/97 GB/s!)
/// - PCE 2 + PCE 3 -> LCE 4 (2 PCEs bonded to NVLink P2P LCE 4)
/// - PCE 4 + PCE 5 -> LCE 5 (2 PCEs bonded to NVLink P2P LCE 5)
/// - PCE 6 -> LCE 6, PCE 7 -> LCE 7 (NVLink P2P LCEs)
/// - GRCE 0 shares LCE 4 (`0x4000_0004`), GRCE 1 shares LCE 5 (`0x4000_0005`).
pub const GV100_NVLINK_PCE2LCE: [u32; 9] = [2, 3, 4, 4, 5, 5, 6, 7, 3];
pub const GV100_NVLINK_GRCE: [u32; 2] = [CE_GRCE_SHARED | 4, CE_GRCE_SHARED | 5];

/// Outcome of scanning `NV_PTOP_DEVICE_INFO(0..63)` (`0x0002_2700`) for `IOCTRL` (`_nv047218rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtopIoctrlLookup {
    /// PTOP listed `TYPE_ENUM == 0x12` (`IOCTRL`) with the given BAR0 PRI base (`0x00a0_0000`).
    Found(u32),
    /// PTOP was populated without an `IOCTRL` record (NVLink absent / fused off).
    Absent,
    /// PTOP reads returned PRI/bus faults (`u32::MAX` / `0xbad*`); fail closed.
    Faulted,
    /// PTOP returned all zeros (unpopulated mock fixture).
    Unpopulated,
}

/// Scans `NV_PTOP_DEVICE_INFO(0..63)` (`0x0002_2700 + 4*i`) for `TYPE_ENUM == 0x12` (`IOCTRL`)
/// and returns its chained `priBase` (`0x00a0_0000` on GV100), matching `_nv047218rm` (`[D]`).
pub fn gv100_find_ioctrl_pri_base<R: RegisterIo>(regs: &mut R) -> PtopIoctrlLookup {
    let mut saw_valid_ptop = false;
    let mut rec_is_ioctrl = false;
    let mut rec_pri_base = 0u32;
    let mut i = 0u32;
    while i < PTOP_DEVICE_INFO_COUNT {
        let w = rd(regs, PTOP_DEVICE_INFO_BASE + i * 4);
        if is_pri_fault_word(w) {
            return PtopIoctrlLookup::Faulted;
        }
        if w == 0 {
            rec_is_ioctrl = false;
            rec_pri_base = 0;
            i += 1;
            continue;
        }
        saw_valid_ptop = true;
        match w & 3 {
            3 => {
                if ((w >> 2) & 0x1fff_ffff) == PTOP_DEVICE_TYPE_IOCTRL {
                    rec_is_ioctrl = true;
                }
            }
            1 => {
                rec_pri_base = w & 0x00ff_f000;
            }
            _ => {}
        }
        if (w & 0x8000_0000) == 0 {
            if rec_is_ioctrl && rec_pri_base != 0 {
                return PtopIoctrlLookup::Found(rec_pri_base);
            }
            rec_is_ioctrl = false;
            rec_pri_base = 0;
        }
        i += 1;
    }
    if saw_valid_ptop {
        PtopIoctrlLookup::Absent
    } else {
        PtopIoctrlLookup::Unpopulated
    }
}

fn gv100_try_discover_ioctrl_links<R: RegisterIo>(
    regs: &mut R,
    pri_base: u32,
    ptop_found: bool,
) -> Option<u8> {
    let w0 = rd(regs, pri_base);
    if is_pri_fault_word(w0) {
        return None;
    }
    if w0 == 0 || ((w0 >> 2) & 0x3f) != IOCTRL_DISCOVERY_DEVICE_IOCTRL {
        // When PTOP located an IOCTRL PRI base, a zero or non-IOCTRL header is invalid
        // (`_nv047224rm` returns `0x56`); fail as `None` so callers retry or fail closed
        // rather than recording `Verified(0)`. Keep `Some(0)` for unpopulated mock fixtures.
        return if ptop_found { None } else { Some(0) };
    }
    let w1 = rd(regs, pri_base + 4);
    if is_pri_fault_word(w1) {
        return None;
    }
    let table_size = (w1 >> 24) & 0x3f;
    if table_size == 0 {
        return Some(0);
    }
    let mut mask = 0u8;
    let mut in_dlpl = false;
    let mut dlpl_id = 0u8;
    let mut i = 0u32;
    while i < table_size {
        let w = rd(regs, pri_base + i * 4);
        if is_pri_fault_word(w) {
            return None;
        }
        if w == 0 {
            in_dlpl = false;
            i += 1;
            continue;
        }
        if (w & 3) == 1 {
            let dev = (w >> 2) & 0x3f;
            let id = (w >> 8) & 0xff;
            if dev == IOCTRL_DISCOVERY_DEVICE_DLPL && id < GV100_MAX_LINKS as u32 {
                in_dlpl = true;
                dlpl_id = id as u8;
            } else {
                in_dlpl = false;
            }
        }
        if (w & 0x8000_0000) == 0 && in_dlpl {
            mask |= 1u8 << dlpl_id;
            in_dlpl = false;
        }
        i += 1;
    }
    let dis = rd(regs, pri_base + IOCTRL_DISABLE_RESET_OFFSET);
    if is_pri_fault_word(dis) {
        return None;
    }
    mask &= !(((dis >> 16) & 0x3f) as u8);
    Some(mask & GV100_LINK_MASK)
}

/// Walks the GV100 IOCTRL discovery table at `pri_base` (`_nv047224rm`, `ioctrlDiscover_GV100`)
/// and masks off init-disabled links from `pri_base + 0x148` bits `[21:16]` (`_nv038017rm`).
/// Returns the 6-bit mask of physically present, enabled GV100 NVLink links (`0..5`).
pub fn gv100_discover_ioctrl_links<R: RegisterIo>(regs: &mut R, pri_base: u32) -> u8 {
    gv100_try_discover_ioctrl_links(regs, pri_base, true).unwrap_or(0)
}

/// Discovers available GV100 NVLink links via exact R580 `NV_PTOP_DEVICE_INFO` (`0x22700`,
/// `_nv047218rm`) -> `IOCTRL` discovery table (`0x00a0_0000`, `device == 0x0b` DLPL,
/// `_nv047224rm`) masked by `~((RD32(pri_base + 0x148) >> 16) & 0x3f)` (`_nv038017rm`).
///
/// Returns `Some(0)` when PTOP/IOCTRL confirms zero links (e.g. TITAN V / PCIe V100) and `None`
/// when a PRI/bus fault (`u32::MAX` / `0xbad*`) or an invalid IOCTRL header at a PTOP-located
/// PRI base interrupted the scan.
pub fn gv100_try_discovered_nvlink_mask<R: RegisterIo>(regs: &mut R) -> Option<u8> {
    let (pri_base, ptop_found) = match gv100_find_ioctrl_pri_base(regs) {
        PtopIoctrlLookup::Found(base) => (base, true),
        PtopIoctrlLookup::Absent => return Some(0),
        PtopIoctrlLookup::Faulted => return None,
        PtopIoctrlLookup::Unpopulated => (IOCTRL_BASE, false),
    };
    gv100_try_discover_ioctrl_links(regs, pri_base, ptop_found)
}

/// Retries [`gv100_try_discovered_nvlink_mask`] once when the first scan fails (`None`),
/// while preserving confirmed `Some(0)` without a second scan.
#[inline]
pub fn gv100_try_discovered_nvlink_mask_with_retry<R: RegisterIo>(regs: &mut R) -> Option<u8> {
    gv100_try_discovered_nvlink_mask(regs).or_else(|| gv100_try_discovered_nvlink_mask(regs))
}

/// Discovers available GV100 NVLink links via exact R580 `NV_PTOP_DEVICE_INFO` (`0x22700`,
/// `_nv047218rm`) -> `IOCTRL` discovery table (`0x00a0_0000`, `device == 0x0b` DLPL,
/// `_nv047224rm`) masked by `~((RD32(pri_base + 0x148) >> 16) & 0x3f)` (`_nv038017rm`).
/// Fails closed to `0` when IOCTRL is absent, in reset, or has no active DLPL entries.
#[inline]
pub fn gv100_discovered_nvlink_mask<R: RegisterIo>(regs: &mut R) -> u8 {
    gv100_try_discovered_nvlink_mask(regs).unwrap_or(0)
}

/// Returns `true` when `master` (`0`, `2`, or `4`) drives at least one discovered link in its
/// `(master, master + 1)` PLL pair (`_nv038279rm`). Prevents issuing `DLCMD_INITPLL` to fused-off
/// PLL pairs on partial-link or 0-link GV100 boards.
#[inline]
pub const fn gv100_pll_master_needed(discovered_mask: u8, master: u8) -> bool {
    matches!(master, 0 | 2 | 4)
        && (discovered_mask & ((1u8 << master) | (1u8 << (master + 1)))) != 0
}

/// Returns the 3-bit PLL pair mask (`bit 0 = pair 0/1`, `bit 1 = pair 2/3`, `bit 2 = pair 4/5`)
/// needed by `discovered_mask` for `PTOP_NVLINK_REFCLK_CFG` (`0x0002_2424`, `_nv021147rm`).
#[inline]
pub const fn gv100_pll_bits(discovered_mask: u8) -> u32 {
    let mut bits = 0u32;
    if gv100_pll_master_needed(discovered_mask, 0) {
        bits |= 1 << 0;
    }
    if gv100_pll_master_needed(discovered_mask, 2) {
        bits |= 1 << 1;
    }
    if gv100_pll_master_needed(discovered_mask, 4) {
        bits |= 1 << 2;
    }
    bits
}

/// Returns the 6-bit mask of PLL master links (`0`, `2`, `4`) required by `discovered_mask`
/// so `IOCTRL_RESET` (`_nv038406rm`) also deasserts a master when only its odd slave is unfused.
#[inline]
pub const fn gv100_pll_master_mask(discovered_mask: u8) -> u8 {
    let mut masters = 0u8;
    if gv100_pll_master_needed(discovered_mask, 0) {
        masters |= 1 << 0;
    }
    if gv100_pll_master_needed(discovered_mask, 2) {
        masters |= 1 << 2;
    }
    if gv100_pll_master_needed(discovered_mask, 4) {
        masters |= 1 << 4;
    }
    masters
}

/// Returns `true` when no GV100 NVLink links are discovered via PTOP/IOCTRL.
#[inline]
pub fn nvlink_is_fused_off<R: RegisterIo>(regs: &mut R) -> bool {
    gv100_discovered_nvlink_mask(regs) == 0
}

/// One topology entry from 580.178.04 `_nv039739rm` (`DAT_00f8f4a0`, stride `0xd4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv100PceLceTopoEntry {
    pub sysmem_links: u32,
    pub max_links_per_peer: u32,
    pub num_peers: u32,
    pub symmetric: bool,
    pub pce2lce: [u32; 9],
    pub grce_config: [u32; 2],
    pub expose_ce_mask: u32,
}

/// Packs `NV_CE_PCE2LCE_CONFIG(0..8)` (bits `0..35`) and `NV_CE_GRCE_CONFIG(0..1)` (`SHARED` +
/// 4-bit target LCE in bits `36..45`) into a compact `u64` key (bit 63 always `0`, so never
/// equal to the uninitialized sentinel `u64::MAX`).
#[inline]
pub const fn gv100_ce_topo_key(pce2lce: &[u32; 9], grce_config: &[u32; 2]) -> u64 {
    let mut key = 0u64;
    let mut i = 0usize;
    while i < 9 {
        key |= ((pce2lce[i] & 0xf) as u64) << (i * 4);
        i += 1;
    }
    let mut g = 0usize;
    while g < 2 {
        let bits = if (grce_config[g] & CE_GRCE_SHARED) != 0 {
            0x10u64 | ((grce_config[g] & 0xf) as u64)
        } else {
            0u64
        };
        key |= bits << (36 + g * 5);
        g += 1;
    }
    key
}

impl Gv100PceLceTopoEntry {
    /// Converts this topology table entry into a [`CeMapping`] so `GpuFacts::ce`,
    /// `CMD_ENGINES` (`0x20800170`), `CMD_CE_2A02`, and `0xc3b5` allocation stay
    /// synchronized with hardware `NV_CE_PCE2LCE_CONFIG` / `NV_CE_GRCE_CONFIG`.
    #[inline]
    pub const fn to_ce_mapping(&self) -> crate::rmapi::providers::kernel_ce::CeMapping {
        crate::rmapi::providers::kernel_ce::CeMapping {
            pce2lce: self.pce2lce,
            grce: self.grce_config,
        }
    }

    /// Packed topology key covering both `pce2lce[0..9]` and `grce_config[0..2]`.
    #[inline]
    pub const fn topo_key(&self) -> u64 {
        gv100_ce_topo_key(&self.pce2lce, &self.grce_config)
    }
}

/// Exact REA-recovered direct (non-NVSwitch) `DAT_00f8f4a0` entries `0..=13` from
/// 580.178.04 `_nv039739rm` (`0x17aaf0`, `.data + 0x10c20`, stride `0xd4`):
/// - `[0]` PCIe-only (`0` NVLinks): `expose = 0x0f`, dedicated GRCEs `[0, 0]`.
/// - `[1..=4]` Sysmem-NVLink topologies (POWER9 / Witherspoon).
/// - `[5..=8]` Dual-V100 / Quadro GV100 topologies: NV2 (`0x1f`), NV3 (`0x3f`), NV4 (`0x3f`), NV6 (`0x3f`).
/// - `[9..=10]` 3-GPU topologies (NV3 / asymmetric NV4).
/// - `[11..=12]` 4-GPU all-to-all NV2 mesh (`3` peers × `2` links, `expose = 0x7f`):
///   `pce2lce = [2, 3, 4, 4, 5, 5, 6, 6, 0]`, `grce = [0, SHARED | 0]` so ALL 3 peer LCEs
///   (LCE 4, 5, 6) are unshared with 2 PCEs each (saturating 48.2 / 96.4 GB/s NV2!).
/// - `[13]` 8-GPU DGX-1 cube (`4` peers × `2` links, `expose = 0xff`): uses
///   [`GV100_NVLINK_PCE2LCE`] (bonding spare PCE 8 to LCE 3) and `grce = [SHARED | 4, SHARED | 5]`.
pub const GV100_TOPO_PCIE_IDX: usize = 0;
pub const GV100_TOPO_DUAL_NV2_IDX: usize = 5;
pub const GV100_TOPO_4GPU_NV2_IDX: usize = 11;
pub const GV100_TOPO_DEFAULT_NVLINK_IDX: usize = 13;

pub const GV100_PCE2LCE_TOPOLOGY_TABLE: [Gv100PceLceTopoEntry; 14] = [
    // [0] PCIe-only (0 NVLinks)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 0,
        num_peers: 0,
        symmetric: true,
        pce2lce: [0xf, 2, 3, 0, 1, 0xf, 0xf, 0xf, 0xf],
        grce_config: [0, 0],
        expose_ce_mask: 0x0f,
    },
    // [1] 2 sysmem links, 2 peers x 2 links
    Gv100PceLceTopoEntry {
        sysmem_links: 2,
        max_links_per_peer: 2,
        num_peers: 2,
        symmetric: true,
        pce2lce: [0xf, 2, 2, 3, 3, 4, 4, 5, 5],
        grce_config: [CE_GRCE_SHARED | 2, CE_GRCE_SHARED | 3],
        expose_ce_mask: 0x3f,
    },
    // [2] 3 sysmem links, 1 peer x 3 links
    Gv100PceLceTopoEntry {
        sysmem_links: 3,
        max_links_per_peer: 3,
        num_peers: 1,
        symmetric: true,
        pce2lce: [0xf, 2, 2, 3, 3, 4, 4, 5, 5],
        grce_config: [CE_GRCE_SHARED | 2, CE_GRCE_SHARED | 3],
        expose_ce_mask: 0x3f,
    },
    // [3] 3 sysmem links, 0 peers
    Gv100PceLceTopoEntry {
        sysmem_links: 3,
        max_links_per_peer: 0,
        num_peers: 0,
        symmetric: true,
        pce2lce: [0xf, 1, 1, 2, 2, 3, 3, 0xf, 0xf],
        grce_config: [CE_GRCE_SHARED | 1, 0],
        expose_ce_mask: 0x0f,
    },
    // [4] 2 sysmem links, 0 peers
    Gv100PceLceTopoEntry {
        sysmem_links: 2,
        max_links_per_peer: 0,
        num_peers: 0,
        symmetric: true,
        pce2lce: [0xf, 1, 1, 2, 2, 3, 3, 0xf, 0xf],
        grce_config: [CE_GRCE_SHARED | 1, 0],
        expose_ce_mask: 0x0f,
    },
    // [5] Dual-V100 NV2 (1 peer x 2 links)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 2,
        num_peers: 1,
        symmetric: true,
        pce2lce: [2, 3, 4, 4, 0, 1, 0xf, 0xf, 0xf],
        grce_config: [0, 0],
        expose_ce_mask: 0x1f,
    },
    // [6] Dual-V100 NV3 (1 peer x 3 links)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 3,
        num_peers: 1,
        symmetric: true,
        pce2lce: [2, 3, 4, 4, 4, 5, 5, 0, 1],
        grce_config: [0, 0],
        expose_ce_mask: 0x3f,
    },
    // [7] Dual-V100 NV4 (1 peer x 4 links)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 4,
        num_peers: 1,
        symmetric: true,
        pce2lce: [2, 2, 3, 4, 4, 4, 4, 5, 5],
        grce_config: [CE_GRCE_SHARED | 2, CE_GRCE_SHARED | 3],
        expose_ce_mask: 0x3f,
    },
    // [8] Dual-V100 NV6 (1 peer x 6 links, #165)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 6,
        num_peers: 1,
        symmetric: true,
        pce2lce: [2, 3, 4, 4, 4, 4, 4, 5, 5],
        grce_config: [CE_GRCE_SHARED | 5, CE_GRCE_SHARED | 3],
        expose_ce_mask: 0x3f,
    },
    // [9] 3-GPU NV3 (2 peers x 3 links)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 3,
        num_peers: 2,
        symmetric: true,
        pce2lce: [2, 3, 4, 5, 0, 4, 5, 0, 0xf],
        grce_config: [0, CE_GRCE_SHARED],
        expose_ce_mask: 0x3f,
    },
    // [10] 3-GPU asymmetric NV4 (2 peers, max 4 links)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 4,
        num_peers: 2,
        symmetric: false,
        pce2lce: [2, 3, 4, 4, 4, 4, 5, 5, 0],
        grce_config: [0, CE_GRCE_SHARED],
        expose_ce_mask: 0x3f,
    },
    // [11] 4-GPU all-to-all NV2 mesh (3 peers x 2 links, symmetric)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 2,
        num_peers: 3,
        symmetric: true,
        pce2lce: [2, 3, 4, 4, 5, 5, 6, 6, 0],
        grce_config: [0, CE_GRCE_SHARED],
        expose_ce_mask: 0x7f,
    },
    // [12] 4-GPU asymmetric NV2 (3 peers, max 2 links)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 2,
        num_peers: 3,
        symmetric: false,
        pce2lce: [2, 3, 4, 4, 5, 5, 6, 6, 0],
        grce_config: [0, CE_GRCE_SHARED],
        expose_ce_mask: 0x7f,
    },
    // [13] 8-GPU DGX-1 cube (4 peers, max 2 links, asymmetric)
    Gv100PceLceTopoEntry {
        sysmem_links: 0,
        max_links_per_peer: 2,
        num_peers: 4,
        symmetric: false,
        pce2lce: GV100_NVLINK_PCE2LCE,
        grce_config: GV100_NVLINK_GRCE,
        expose_ce_mask: 0xff,
    },
];

/// Selects the upfront GV100 PCE2LCE topology before peer discovery from `discovered_mask`:
/// - `0` links (TITAN V / PCIe V100): entry `[0]` (`expose_ce_mask = 0x0f`, PCIe-only)
/// - `1..=2` links (2-link fused board): entry `[5]` (`expose_ce_mask = 0x1f`, LCE 4 2-PCE)
/// - `3..=6` links (Tesla V100-SXM2 / Quadro GV100 6-link IOCTRL): entry `[13]` (`expose_ce_mask = 0xff`)
#[inline]
pub fn initial_gv100_pce2lce_topology(discovered_mask: u8) -> &'static Gv100PceLceTopoEntry {
    let links = (discovered_mask & GV100_LINK_MASK).count_ones();
    if links == 0 {
        &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX]
    } else if links <= 2 {
        &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DUAL_NV2_IDX]
    } else {
        &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX]
    }
}

/// Selects the matching `DAT_00f8f4a0` PCE2LCE entry for the GPU's `discovered_mask` and
/// active peer topology:
/// - `0` discovered links or no peers/sysmem links: entry `[0]` (`expose = 0x0f`, PCIe-only).
/// - `1..=2` discovered links with `sysmem_links == 0 && num_peers == 1` (healthy 2-link or
///   degraded 1-link NV2): entry `[5]` (`expose = 0x1f`, dedicated GRCE0/1 + 2-PCE LCE4;
///   sysmem-link and multi-peer topologies fall through to the exact table lookup/fallback).
/// - `3..=6` discovered links (Quadro GV100 / Tesla V100-SXM2) or multi-peer/sysmem topologies:
///   matches exact `DAT_00f8f4a0` entries `[0..=13]`, with partial 4-GPU NV2 fallback (`[11]`)
///   and 8-GPU cube fallback (`[13]`).
pub fn select_gv100_pce2lce_topology_for_links(
    discovered_mask: u8,
    sysmem_links: u32,
    max_links_per_peer: u32,
    num_peers: u32,
) -> &'static Gv100PceLceTopoEntry {
    let discovered_links = (discovered_mask & GV100_LINK_MASK).count_ones();
    if discovered_links == 0 || (sysmem_links == 0 && num_peers == 0) {
        return &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];
    }
    if discovered_links <= 2 && sysmem_links == 0 && num_peers == 1 {
        return &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DUAL_NV2_IDX];
    }
    for entry in &GV100_PCE2LCE_TOPOLOGY_TABLE {
        if entry.sysmem_links == sysmem_links
            && entry.max_links_per_peer == max_links_per_peer
            && entry.num_peers == num_peers
        {
            return entry;
        }
    }
    // Partial/intermediate multi-peer NV2 discovery (e.g. 2 peers x 2 links while a 4-GPU
    // mesh is still bringing up its 4th GPU): use 4-GPU NV2 (`[11]`, 2 PCEs per peer LCE).
    if sysmem_links == 0 && max_links_per_peer == 2 && num_peers == 2 {
        return &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_4GPU_NV2_IDX];
    }
    // Multi-peer SXM2 fallback (e.g. 8-GPU cube).
    &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX]
}

/// Writes GV100 copy-engine prod and pipelined option registers (`0x104204=0x40`,
/// `0x104200=0xc242`, `0x104414+pce*0x80=0xa`) without touching PCE2LCE/GRCE maps.
fn write_gv100_ce_opt_regs_checked<R: RegisterIo>(regs: &mut R) -> Result<(), nv_rs_abi::NvStatus> {
    regs.write32(CE_PCE_OPT, 0x0000_0040)?;
    regs.write32(CE_LCE_OPT, 0x0000_c242)?;
    for pce in 0u32..9u32 {
        regs.write32(
            CE_PCE_PIPELINED_BASE + pce * CE_PCE_PIPELINED_STRIDE,
            0x0000_000a,
        )?;
    }
    Ok(())
}

/// Selects the matching `DAT_00f8f4a0` PCE2LCE entry for a 6-link SXM2 or fused-off GV100.
/// For per-link fused boards (e.g. 2-link Quadro GV100), prefer
/// [`select_gv100_pce2lce_topology_for_links`].
pub fn select_gv100_pce2lce_topology(
    nvlink_fused_off: bool,
    sysmem_links: u32,
    max_links_per_peer: u32,
    num_peers: u32,
) -> &'static Gv100PceLceTopoEntry {
    let mask = if nvlink_fused_off { 0 } else { GV100_LINK_MASK };
    select_gv100_pce2lce_topology_for_links(mask, sysmem_links, max_links_per_peer, num_peers)
}

/// Programs GV100 CE PCE2LCE / GRCE registers for the selected topology entry and returns
/// the `expose_ce_mask`, propagating any BAR0 write failure.
pub fn configure_gv100_ce_pce2lce_for_topology<R: RegisterIo>(
    regs: &mut R,
    entry: &Gv100PceLceTopoEntry,
) -> Result<u32, nv_rs_abi::NvStatus> {
    write_gv100_ce_opt_regs_checked(regs)?;
    write_gv100_pce2lce_map(regs, &entry.pce2lce, &entry.grce_config)?;
    Ok(entry.expose_ce_mask)
}

/// `NV_PMC_ENABLE` and its GV100 copy-engine bits (CE0..CE8), as used by the runtime
/// PCE2LCE reprogram and fault recovery in `rmapi_engine.rs`.
pub const PMC_ENABLE: u32 = 0x0000_0200;
pub const PMC_ENABLE_ALL_CE: u32 = (1 << 6)
    | (1 << 7)
    | (1 << 9)
    | (1 << 10)
    | (1 << 11)
    | (1 << 21)
    | (1 << 22)
    | (1 << 23)
    | (1 << 24);

/// GV100 `NV_PMC_ENABLE` (`0x200`) reset bit for a single async CE runlist (`6..=12`, LCE2..LCE8),
/// decoded directly from GV100 `NV_PTOP_DEVICE_INFO` (`0x22700`, physical `0000:b3:00.0`).
/// Returns `0` for GR0 (`0`) and any non-CE runlist so single-runlist RC recovery never resets
/// unrelated copy engines.
pub const fn gv100_ce_pmc_enable_bit_for_runlist(runlist: u32) -> u32 {
    match runlist {
        6 => 1 << 21,  // LCE2
        7 => 1 << 22,  // LCE3 (Scrub-CE)
        8 => 1 << 23,  // LCE4
        9 => 1 << 24,  // LCE5
        10 => 1 << 9,  // LCE6
        11 => 1 << 10, // LCE7
        12 => 1 << 11, // LCE8
        _ => 0,
    }
}

fn read_gv100_pce2lce_map<R: RegisterIo>(regs: &mut R) -> Option<([u32; 9], [u32; 2])> {
    let mut pce2lce = [0u32; 9];
    for (pce, slot) in pce2lce.iter_mut().enumerate() {
        let w = regs
            .read32(CE_PCE2LCE_CONFIG_BASE + (pce as u32) * 4)
            .ok()?;
        if is_pri_fault_word(w) {
            return None;
        }
        *slot = w;
    }
    let g0 = regs.read32(CE_GRCE_CONFIG_0).ok()?;
    let g1 = regs.read32(CE_GRCE_CONFIG_1).ok()?;
    if is_pri_fault_word(g0) || is_pri_fault_word(g1) {
        return None;
    }
    Some((pce2lce, [g0, g1]))
}

fn gv100_pce2lce_words_match(
    cur_pce: &[u32; 9],
    cur_grce: &[u32; 2],
    want_pce: &[u32; 9],
    want_grce: &[u32; 2],
) -> bool {
    for i in 0..9 {
        if (cur_pce[i] & 0xf) != (want_pce[i] & 0xf) {
            return false;
        }
    }
    let grce_mask = CE_GRCE_SHARED | 0xf;
    (cur_grce[0] & grce_mask) == (want_grce[0] & grce_mask)
        && (cur_grce[1] & grce_mask) == (want_grce[1] & grce_mask)
}

fn write_gv100_pce2lce_map<R: RegisterIo>(
    regs: &mut R,
    pce2lce: &[u32; 9],
    grce_config: &[u32; 2],
) -> Result<(), nv_rs_abi::NvStatus> {
    regs.write32(CE_GRCE_CONFIG_0, 0)?;
    regs.write32(CE_GRCE_CONFIG_1, 0)?;
    for (pce, &lce) in pce2lce.iter().enumerate() {
        regs.write32(CE_PCE2LCE_CONFIG_BASE + (pce as u32) * 4, lce)?;
    }
    regs.write32(CE_GRCE_CONFIG_0, grce_config[0])?;
    regs.write32(CE_GRCE_CONFIG_1, grce_config[1])?;
    Ok(())
}

/// Returns `true` when `NV_CE_PCE2LCE_CONFIG(0..8)` and `NV_CE_GRCE_CONFIG(0..1)` already
/// hold `entry` and none of the register reads return `u32::MAX` or a PRI error (`0xbadxxxxx`).
pub fn gv100_pce2lce_matches<R: RegisterIo>(regs: &mut R, entry: &Gv100PceLceTopoEntry) -> bool {
    read_gv100_pce2lce_map(regs).is_some_and(|(pce, grce)| {
        gv100_pce2lce_words_match(&pce, &grce, &entry.pce2lce, &entry.grce_config)
    })
}

/// Result of inspecting GV100 `NV_CE_PCE2LCE_CONFIG(0..8)` and `NV_CE_GRCE_CONFIG(0..1)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gv100CeMapProbe {
    /// Hardware holds a verified PCIe (`GV100_PCE2LCE_TOPOLOGY_TABLE[0]`) or 1:1 reset-default map.
    NotBonded,
    /// Hardware holds one of the bonded NVLink PCE2LCE maps (`GV100_PCE2LCE_TOPOLOGY_TABLE[1..]`).
    BondedNvlink,
    /// Hardware holds another readable map (for example a partial or interrupted write) that is
    /// neither a verified PCIe/1:1 map nor a known bonded topology; requires restoration.
    PartialOrUnknown,
    /// One or more CE map registers failed to read or returned a PRI fault (`u32::MAX` / `0xbad*`).
    Unreadable,
}

impl Gv100CeMapProbe {
    /// Returns `true` unless hardware is positively confirmed to hold a PCIe or 1:1 default map.
    #[inline]
    pub const fn needs_default_restore(self) -> bool {
        !matches!(self, Self::NotBonded)
    }
}

fn gv100_pce2lce_words_classify(pce: &[u32; 9], grce: &[u32; 2]) -> Gv100CeMapProbe {
    let pcie = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];
    if gv100_pce2lce_words_match(pce, grce, &pcie.pce2lce, &pcie.grce_config)
        || gv100_pce2lce_words_match(pce, grce, &GV100_DEFAULT_PCE2LCE, &GV100_DEFAULT_GRCE)
    {
        return Gv100CeMapProbe::NotBonded;
    }
    if GV100_PCE2LCE_TOPOLOGY_TABLE[1..]
        .iter()
        .any(|entry| gv100_pce2lce_words_match(pce, grce, &entry.pce2lce, &entry.grce_config))
    {
        Gv100CeMapProbe::BondedNvlink
    } else {
        Gv100CeMapProbe::PartialOrUnknown
    }
}

/// Inspects `NV_CE_PCE2LCE_CONFIG(0..8)` and `NV_CE_GRCE_CONFIG(0..1)`, returning `NotBonded`
/// only for a positively verified PCIe (`Table[0]`) or 1:1 reset-default map, so partial/unknown
/// maps and read faults are routed through verified restoration.
pub fn gv100_ce_probe_bonded_map<R: RegisterIo>(regs: &mut R) -> Gv100CeMapProbe {
    let Some((pce, grce)) = read_gv100_pce2lce_map(regs) else {
        return Gv100CeMapProbe::Unreadable;
    };
    gv100_pce2lce_words_classify(&pce, &grce)
}

/// GV100 `NV_PMC_BOOT_0`.
const PMC_BOOT_0_GV100: u32 = 0x1400_00a1;

/// Outcome of pre-reset GV100 PCE2LCE prebonding in [`prebond_gv100_ce_pce2lce`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gv100CePrebondOutcome {
    /// Not a GV100, CEs already enabled, NVLink absent, or hardware already matches the
    /// upfront map (zero register writes performed).
    Unchanged,
    /// Upfront NVLink PCE2LCE/GRCE map was programmed in reset and verified via readback.
    Prebonded,
    /// Programming or verifying the target map failed; the fallback 1:1 default map was
    /// programmed and verified in reset so the first CE enable still starts from a clean map.
    RepairedDefault,
    /// Programming/verifying the target map failed and repairing the 1:1 default map also
    /// failed; hardware map is unconfirmed and the caller must abort before enabling CEs.
    Failed,
}

/// Before the first engine reset of a bring-up: if CE0..CE8 are still disabled in
/// `NV_PMC_ENABLE` (as stock `nvidia.ko` leaves them on unload) and NVLink is present, writes
/// and verifies the upfront NVLink PCE2LCE/GRCE map selected by [`initial_gv100_pce2lce_topology`]
/// (`Table[5]` for 1..=2 links on Quadro GV100, `Table[13]` for 3..=6 links on V100-SXM2) so the
/// CEs come out of reset already bonded.
///
/// If writing or readback verification fails, attempts a checked 1:1 default-map repair while CEs
/// remain in reset (`RepairedDefault`), or returns `Failed` so the caller aborts before the first
/// CE enable. Matching maps perform zero writes (`Unchanged`).
///
/// The later `reset_and_configure_gv100_ce_pce2lce` then finds the map in place. Without
/// this, a GPU handed over warm from stock (PCIe map `[f, 2, 3, 0, 1, f, f, f, f]`) can keep
/// PCE 8 out of LCE 3, and the CE3 scrubber's first memset never completes (#134).
pub fn prebond_gv100_ce_pce2lce<R: RegisterIo>(regs: &mut R) -> Gv100CePrebondOutcome {
    if rd(regs, 0) != PMC_BOOT_0_GV100 {
        return Gv100CePrebondOutcome::Unchanged;
    }
    let pmc = rd(regs, PMC_ENABLE);
    if is_pri_fault_word(pmc) || pmc & PMC_ENABLE_ALL_CE != 0 {
        return Gv100CePrebondOutcome::Unchanged;
    }
    let discovered_mask = match gv100_try_discovered_nvlink_mask_with_retry(regs) {
        Some(0) => return Gv100CePrebondOutcome::Unchanged,
        Some(mask) => mask,
        None => {
            // Discovery faulted on both attempts: never skip prebond blindly while CEs are still
            // in reset (a warm stock PCIe handoff would leave PCE 8 unbonded on first CE enable).
            // Repair to the verified 1:1 default map in reset, or fail closed if repair fails.
            return if restore_gv100_ce_pce2lce_default_checked(regs) {
                Gv100CePrebondOutcome::RepairedDefault
            } else {
                Gv100CePrebondOutcome::Failed
            };
        }
    };
    let entry = initial_gv100_pce2lce_topology(discovered_mask);
    if gv100_pce2lce_matches(regs, entry) {
        return Gv100CePrebondOutcome::Unchanged;
    }
    if write_gv100_pce2lce_map(regs, &entry.pce2lce, &entry.grce_config).is_ok()
        && gv100_pce2lce_matches(regs, entry)
    {
        return Gv100CePrebondOutcome::Prebonded;
    }
    if restore_gv100_ce_pce2lce_default_checked(regs) {
        Gv100CePrebondOutcome::RepairedDefault
    } else {
        Gv100CePrebondOutcome::Failed
    }
}

/// Verifies or repairs GV100 `NV_CE_PCE2LCE_CONFIG(0..8)` / `NV_CE_GRCE_CONFIG(0..1)` while
/// holding CE0..CE8 in reset (`NV_PMC_ENABLE`), used on reopen after a prior open left the
/// device-level `gv100_ce_map_unconfirmed` flag set.
///
/// Leaves CE0..CE8 held in reset so `mc_load::load` only brings CEs out of reset after this
/// returns `true` (confirming either an already-verified PCIe/1:1 default map or a freshly
/// written and readback-verified 1:1 default map in reset). Returns `false` on any PRI, write,
/// or readback failure so the caller aborts before `mc_load` can enable copy engines.
pub fn repair_unconfirmed_gv100_ce_map<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    mut delay_us: D,
) -> bool {
    let Ok(boot0) = regs.read32(0) else {
        return false;
    };
    if boot0 == 0 || is_pri_fault_word(boot0) {
        return false;
    }
    if boot0 != PMC_BOOT_0_GV100 {
        return true;
    }
    let Ok(pmc) = regs.read32(PMC_ENABLE) else {
        return false;
    };
    if is_pri_fault_word(pmc) {
        return false;
    }
    if (pmc & PMC_ENABLE_ALL_CE) != 0 {
        if regs.write32(PMC_ENABLE, pmc & !PMC_ENABLE_ALL_CE).is_err() {
            return false;
        }
        let reset_ok = matches!(
            regs.read32(PMC_ENABLE),
            Ok(v) if !is_pri_fault_word(v) && (v & PMC_ENABLE_ALL_CE) == 0
        );
        if !reset_ok {
            return false;
        }
        delay_us(20);
    }
    if gv100_ce_probe_bonded_map(regs) == Gv100CeMapProbe::NotBonded {
        return true;
    }
    restore_gv100_ce_pce2lce_default_checked(regs)
}

/// Hardware 1:1 reset default `NV_CE_PCE2LCE_CONFIG(0..8)` and `NV_CE_GRCE_CONFIG(0..1)`.
const GV100_DEFAULT_PCE2LCE: [u32; 9] = [0, 1, 2, 3, 4, 5, 6, 7, 8];
const GV100_DEFAULT_GRCE: [u32; 2] = [0, 0];

/// Programs `entry` like `configure_gv100_ce_pce2lce_for_topology`. When the hardware map
/// differs, it first writes the PCE2LCE and GRCE words with CE0..CE8 held in reset through
/// `NV_PMC_ENABLE`, confirms readback while still in reset, then releases them and writes the
/// per-CE prod and pipelined option registers on the running engines.
///
/// A PCE that the previous owner left unassigned (`0xf`) does not pick up a new bonding while
/// its CE is running: after stock `nvidia.ko` (which leaves the PCIe map
/// `[f, 2, 3, 0, 1, f, f, f, f]`) PCE 8 never joins LCE 3, the internal CE3 scrubber's first
/// memset never completes, and every later `NV01_MEMORY_LOCAL_USER` alloc fails with
/// `NV_ERR_TIMEOUT` (#134).
pub fn reset_and_configure_gv100_ce_pce2lce<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    entry: &Gv100PceLceTopoEntry,
    mut delay_us: D,
) -> Result<u32, nv_rs_abi::NvStatus> {
    let pmc = regs.read32(PMC_ENABLE)?;
    if is_pri_fault_word(pmc) {
        return Err(crate::rmapi::status::INVALID_STATE);
    }
    let needs_reprogram = !gv100_pce2lce_matches(regs, entry);
    let ce_in_reset = (pmc & PMC_ENABLE_ALL_CE) != PMC_ENABLE_ALL_CE;
    if needs_reprogram {
        regs.write32(PMC_ENABLE, pmc & !PMC_ENABLE_ALL_CE)?;
        let held = regs.read32(PMC_ENABLE)?;
        if is_pri_fault_word(held) || (held & PMC_ENABLE_ALL_CE) != 0 {
            return Err(crate::rmapi::status::INVALID_STATE);
        }
        delay_us(20);
        write_gv100_pce2lce_map(regs, &entry.pce2lce, &entry.grce_config)?;
        if !gv100_pce2lce_matches(regs, entry) {
            // Keep CE0..CE8 held in reset when map readback verification fails so engines
            // never come out of reset with an unconfirmed PCE-to-LCE mapping.
            return Err(crate::rmapi::status::INVALID_STATE);
        }
    }
    if needs_reprogram || ce_in_reset {
        regs.write32(PMC_ENABLE, pmc | PMC_ENABLE_ALL_CE)?;
        let after = regs.read32(PMC_ENABLE)?;
        if is_pri_fault_word(after) || (after & PMC_ENABLE_ALL_CE) != PMC_ENABLE_ALL_CE {
            return Err(crate::rmapi::status::INVALID_STATE);
        }
        delay_us(20);
    }
    // Option/prod registers land on running engines; never rewrite the already-verified
    // PCE2LCE/GRCE map after releasing CE reset.
    write_gv100_ce_opt_regs_checked(regs)?;
    Ok(entry.expose_ce_mask)
}

/// Programs GV100 `NV_CE_PCE2LCE_CONFIG(0..8)`, `NV_CE_GRCE_CONFIG(0..1)`, and CE prod/pipelined
/// registers (`0x104204=0x40`, `0x104200=0xc242`, `0x104414+pce*0x80=0xa`) using the exact
/// `580.178.04` `_nv019124rm` + `b3-bar0.txt` sequence.
pub fn configure_gv100_ce_pce2lce<R: RegisterIo>(regs: &mut R) -> Result<(), nv_rs_abi::NvStatus> {
    configure_gv100_ce_pce2lce_for_topology(
        regs,
        &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX],
    )
    .map(|_| ())
}

/// Restores GV100 `NV_CE_PCE2LCE_CONFIG(0..8)` and `NV_CE_GRCE_CONFIG(0..1)` to 1:1 reset
/// defaults and verifies the hardware readback matches. Returns `true` only when every write
/// succeeds and all 11 words read back equal to `[0..9]` / `[0, 0]`.
pub fn restore_gv100_ce_pce2lce_default_checked<R: RegisterIo>(regs: &mut R) -> bool {
    write_gv100_pce2lce_map(regs, &GV100_DEFAULT_PCE2LCE, &GV100_DEFAULT_GRCE).is_ok()
        && read_gv100_pce2lce_map(regs).is_some_and(|(pce, grce)| {
            gv100_pce2lce_words_match(&pce, &grce, &GV100_DEFAULT_PCE2LCE, &GV100_DEFAULT_GRCE)
        })
}

/// Target `NV_PMC_ENABLE` CE-bit state to restore after
/// [`reset_and_restore_gv100_ce_pce2lce_default`] verifies the 1:1 default map in reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gv100CeRestoreMode {
    /// Enable all CE0..CE8 bits (`pmc | PMC_ENABLE_ALL_CE`) before entering PCIe runtime hold.
    EnableAll,
    /// Restore the pre-reset `NV_PMC_ENABLE` value read on entry (immediate teardown cleanup).
    PreserveCurrent,
    /// Restore the exact retained CE enable bits (`ce_bits & PMC_ENABLE_ALL_CE`) captured prior to
    /// the first reset/teardown attempt (deferred retirement recovery across retries).
    RestoreCeBits(u32),
}

/// Resets GV100 CE0..CE8 via `NV_PMC_ENABLE`, writes the 1:1 hardware default
/// `NV_CE_PCE2LCE_CONFIG(0..8)` / `NV_CE_GRCE_CONFIG(0..1)` map while CEs are confirmed in
/// reset, verifies readback of all 11 words in reset, and releases reset to `mode` only after
/// map readback passes.
///
/// Returns `true` only when the map readback AND the intended post-restore `NV_PMC_ENABLE` CE
/// enable bits verify; on any in-reset failure, leaves CE0..CE8 in reset and returns `false`.
pub fn reset_and_restore_gv100_ce_pce2lce_default<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    mode: Gv100CeRestoreMode,
    mut delay_us: D,
) -> bool {
    let Ok(pmc) = regs.read32(PMC_ENABLE) else {
        return false;
    };
    if is_pri_fault_word(pmc) {
        return false;
    }
    if (pmc & PMC_ENABLE_ALL_CE) != 0 {
        if regs.write32(PMC_ENABLE, pmc & !PMC_ENABLE_ALL_CE).is_err() {
            return false;
        }
        let reset_ok = matches!(
            regs.read32(PMC_ENABLE),
            Ok(v) if !is_pri_fault_word(v) && (v & PMC_ENABLE_ALL_CE) == 0
        );
        if !reset_ok {
            return false;
        }
        delay_us(20);
    }
    if !restore_gv100_ce_pce2lce_default_checked(regs) {
        return false;
    }
    let (target_pmc, verify_exact) = match mode {
        Gv100CeRestoreMode::EnableAll => (pmc | PMC_ENABLE_ALL_CE, false),
        Gv100CeRestoreMode::PreserveCurrent => (pmc, true),
        Gv100CeRestoreMode::RestoreCeBits(bits) => (
            (pmc & !PMC_ENABLE_ALL_CE) | (bits & PMC_ENABLE_ALL_CE),
            true,
        ),
    };
    let release_ce = (target_pmc & PMC_ENABLE_ALL_CE) != 0;
    if release_ce && regs.write32(PMC_ENABLE, target_pmc).is_err() {
        return false;
    }
    let pmc_ok = matches!(
        regs.read32(PMC_ENABLE),
        Ok(v) if !is_pri_fault_word(v)
            && if verify_exact {
                v == target_pmc
            } else {
                (v & PMC_ENABLE_ALL_CE) == (target_pmc & PMC_ENABLE_ALL_CE)
            }
    );
    if release_ce {
        delay_us(20);
    }
    pmc_ok
}

/// Encodes a unique 64-bit AN0 discovery token for `(gpu_id, link)`.
#[inline]
pub const fn make_discovery_token(gpu_id: u32, link: u8) -> u64 {
    0x4e56_0000_0000_0000u64 | ((gpu_id as u64) << 8) | (link as u64)
}

/// Decodes a 64-bit AN0 discovery token produced by `make_discovery_token`.
#[inline]
pub const fn parse_discovery_token(token: u64) -> Option<(u32, u8)> {
    if (token >> 48) != 0x4e56 {
        return None;
    }
    let gpu_id = ((token >> 8) & 0xffff_ffff) as u32;
    let link = (token & 0xff) as u8;
    if gpu_id == 0 || (link as usize) >= GV100_MAX_LINKS {
        return None;
    }
    Some((gpu_id, link))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::test_mmio::MockBar0;
    use nv_rs_abi::NvStatus;

    fn seed_ioctrl(bar0: &mut MockBar0, link_mask: u8) {
        for (i, &w) in mock_ioctrl_discovery(link_mask).iter().enumerate() {
            bar0.set(IOCTRL_BASE + (i as u32) * 4, w);
        }
    }

    fn seed_ptop_sxm(bar0: &mut MockBar0) {
        bar0.set(PTOP_DEVICE_INFO_BASE + 39 * 4, 0x800b_320e)
            .set(PTOP_DEVICE_INFO_BASE + 40 * 4, 0x8000_004b)
            .set(PTOP_DEVICE_INFO_BASE + 41 * 4, 0x00a0_0001);
    }

    fn seed_ptop_pcie(bar0: &mut MockBar0) {
        bar0.set(PTOP_DEVICE_INFO_BASE, 0x8006_183e)
            .set(PTOP_DEVICE_INFO_BASE + 4, 0x8000_0003)
            .set(PTOP_DEVICE_INFO_BASE + 8, 0x0040_0205);
    }

    fn seed_ce_map(bar0: &mut MockBar0, pmc: u32, pce2lce: &[u32; 9], grce: &[u32; 2]) {
        bar0.set(0, PMC_BOOT_0_GV100)
            .set(PMC_ENABLE, pmc)
            .set(CE_GRCE_CONFIG_0, grce[0])
            .set(CE_GRCE_CONFIG_1, grce[1]);
        for (i, &v) in pce2lce.iter().enumerate() {
            bar0.set(CE_PCE2LCE_CONFIG_BASE + (i as u32) * 4, v);
        }
    }

    fn ce_bar0(pmc: u32, pce2lce: &[u32; 9], grce: &[u32; 2], link_mask: u8) -> MockBar0 {
        let mut bar0 = MockBar0::new();
        seed_ioctrl(&mut bar0, link_mask);
        seed_ce_map(&mut bar0, pmc, pce2lce, grce);
        bar0
    }

    fn read_ce_map(bar0: &MockBar0) -> ([u32; 9], [u32; 2]) {
        let mut pce = [0u32; 9];
        for (i, slot) in pce.iter_mut().enumerate() {
            *slot = bar0.get(CE_PCE2LCE_CONFIG_BASE + (i as u32) * 4);
        }
        (
            pce,
            [bar0.get(CE_GRCE_CONFIG_0), bar0.get(CE_GRCE_CONFIG_1)],
        )
    }

    fn is_ce_map_reg(off: u32) -> bool {
        off == CE_GRCE_CONFIG_0
            || off == CE_GRCE_CONFIG_1
            || (CE_PCE2LCE_CONFIG_BASE..CE_PCE2LCE_CONFIG_BASE + 36).contains(&off)
    }

    fn ce_map_or_pmc_writes(bar0: &MockBar0) -> usize {
        bar0.writes
            .iter()
            .filter(|&&(off, _)| off == PMC_ENABLE || is_ce_map_reg(off))
            .count()
    }

    fn fail_ce_map_writes(bar0: &mut MockBar0, err: NvStatus) {
        bar0.fail_writes(CE_GRCE_CONFIG_0, err)
            .fail_writes(CE_GRCE_CONFIG_1, err);
        for i in 0..9u32 {
            bar0.fail_writes(CE_PCE2LCE_CONFIG_BASE + i * 4, err);
        }
    }

    fn set_ce_map_read_only(bar0: &mut MockBar0, ro: bool) {
        for off in [CE_GRCE_CONFIG_0, CE_GRCE_CONFIG_1]
            .into_iter()
            .chain((0..9u32).map(|i| CE_PCE2LCE_CONFIG_BASE + i * 4))
        {
            if ro {
                bar0.read_only_regs.insert(off);
            } else {
                bar0.read_only_regs.remove(&off);
            }
        }
    }

    /// Replays `bar0.writes` from `initial_pmc`, asserting every CE map write occurred while
    /// `PMC_ENABLE & PMC_ENABLE_ALL_CE == 0`, and returns the number of CE map writes.
    fn assert_ce_map_writes_in_reset(bar0: &MockBar0, initial_pmc: u32) -> usize {
        let mut pmc = initial_pmc;
        let mut count = 0usize;
        for &(off, val) in &bar0.writes {
            if off == PMC_ENABLE {
                pmc = val;
            } else if is_ce_map_reg(off) {
                assert_eq!(
                    pmc & PMC_ENABLE_ALL_CE,
                    0,
                    "CE map write {off:#x} while CEs out of reset (pmc={pmc:#x})"
                );
                count += 1;
            }
        }
        count
    }

    /// Thin `MockBar0` wrapper implementing MINION `FLCN_CPUCTL` boot and `DLPL_LINK_CHANGE`
    /// hardware state transitions for boot/link-init tests.
    struct MinionBar0(MockBar0);

    impl MinionBar0 {
        fn new(link_mask: u8) -> Self {
            let mut bar0 = MockBar0::new();
            bar0.set(0, PMC_BOOT_0_GV100)
                .set(HSHUB_CONFIG0, HSHUB_CONFIG0_ALL_PCIE);
            seed_ioctrl(&mut bar0, link_mask);
            for link in 0..6u32 {
                let dlcmd = MINION_DL_CMD_BASE + link * 4;
                bar0.set(dlcmd, DL_CMD_READY).set_read_only(dlcmd);
                let base = DLPL_BASE + link * LINK_STRIDE;
                bar0.set(base + DLPL_TX_AN0_CTRL, 0x0100_0008)
                    .set_read_only(base + DLPL_TX_AN0_CTRL)
                    .set(base + DLPL_RX_AN0_CTRL, 0x0100_0008)
                    .set_read_only(base + DLPL_RX_AN0_CTRL);
            }
            Self(bar0)
        }
    }

    impl RegisterIo for MinionBar0 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.0.rd32(offset)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.0.wr32(offset, value)?;
            if offset == MINION_BASE + FLCN_CPUCTL && value == 0x2 {
                self.0.set(MINION_STATUS, MINION_STATUS_BOOT);
            } else if (DLPL_BASE..DLPL_BASE + 6 * LINK_STRIDE).contains(&offset)
                && (offset - DLPL_BASE) % LINK_STRIDE == DLPL_LINK_CHANGE
            {
                let link = (offset - DLPL_BASE) / LINK_STRIDE;
                match value & 0xff {
                    0x14 | 0x24 => {
                        self.0.set(
                            DLPL_BASE + link * LINK_STRIDE + DLPL_LINK_STATE,
                            u32::from(LINK_STATE_SWCFG),
                        );
                    }
                    0x34 => {
                        self.0.set(
                            DLPL_BASE + link * LINK_STRIDE + DLPL_LINK_STATE,
                            u32::from(LINK_STATE_ACTIVE),
                        );
                    }
                    _ => {}
                }
            }
            Ok(())
        }
    }

    #[test]
    fn pce2lce_after_stock_handoff_is_written_with_ce_held_in_reset() {
        let pcie = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];
        let mut regs = ce_bar0(
            0x1fec_dff1,
            &pcie.pce2lce,
            &pcie.grce_config,
            GV100_LINK_MASK,
        );
        let entry = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX];
        let mut delays = 0;
        reset_and_configure_gv100_ce_pce2lce(&mut regs, entry, |_| delays += 1).unwrap();
        assert_eq!(
            read_ce_map(&regs),
            (GV100_NVLINK_PCE2LCE, GV100_NVLINK_GRCE)
        );
        assert_eq!(regs.get(PMC_ENABLE), 0x1fec_dff1 | PMC_ENABLE_ALL_CE);
        assert_eq!(delays, 2);
        // The full map (2 GRCE clears + 9 PCE2LCE + 2 GRCE targets) is written ONLY while CEs
        // are held in reset (never rewritten after release).
        assert_eq!(assert_ce_map_writes_in_reset(&regs, 0x1fec_dff1), 13);
    }

    #[test]
    fn prebond_writes_map_only_while_ce_are_disabled() {
        // Stock unloaded: CE bits clear, PCIe map left behind.
        let pcie = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];
        let mut regs = ce_bar0(
            0x4200_1120,
            &pcie.pce2lce,
            &pcie.grce_config,
            GV100_LINK_MASK,
        );
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut regs),
            Gv100CePrebondOutcome::Prebonded
        );
        assert_eq!(
            read_ce_map(&regs),
            (GV100_NVLINK_PCE2LCE, GV100_NVLINK_GRCE)
        );
        assert_eq!(regs.get(PMC_ENABLE), 0x4200_1120);
        assert_eq!(ce_map_or_pmc_writes(&regs), 13);
        let writes_before = ce_map_or_pmc_writes(&regs);
        // Already bonded: nothing to do (zero PCE, GRCE, or PMC writes). If CEs are still in
        // reset, configure brings them out of reset once without an extra reset-assert; once
        // running, it skips CE reset and performs zero map/PMC writes.
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut regs),
            Gv100CePrebondOutcome::Unchanged
        );
        assert_eq!(ce_map_or_pmc_writes(&regs), writes_before);
        let mut delays = 0;
        reset_and_configure_gv100_ce_pce2lce(
            &mut regs,
            &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX],
            |_| delays += 1,
        )
        .unwrap();
        assert_eq!(delays, 1);
        assert_eq!(ce_map_or_pmc_writes(&regs), writes_before + 1);
        assert_eq!(regs.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE, PMC_ENABLE_ALL_CE);
        let writes_after_enable = ce_map_or_pmc_writes(&regs);
        let mut delays = 0;
        reset_and_configure_gv100_ce_pce2lce(
            &mut regs,
            &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX],
            |_| delays += 1,
        )
        .unwrap();
        assert_eq!(delays, 0);
        assert_eq!(ce_map_or_pmc_writes(&regs), writes_after_enable);
        // CEs running: never touch the map here.
        let mut regs = ce_bar0(
            0x1fec_dff1,
            &pcie.pce2lce,
            &pcie.grce_config,
            GV100_LINK_MASK,
        );
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut regs),
            Gv100CePrebondOutcome::Unchanged
        );
        assert_eq!(ce_map_or_pmc_writes(&regs), 0);
    }

    #[test]
    fn pce2lce_already_programmed_skips_ce_reset_unless_grce_differs() {
        let mut regs = ce_bar0(
            0x1fec_dff1,
            &GV100_NVLINK_PCE2LCE,
            &GV100_NVLINK_GRCE,
            GV100_LINK_MASK,
        );
        let mut delays = 0;
        reset_and_configure_gv100_ce_pce2lce(
            &mut regs,
            &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX],
            |_| delays += 1,
        )
        .unwrap();
        assert_eq!(delays, 0);
        assert!(regs.writes_to(PMC_ENABLE).is_empty());

        // Same pce2lce but stale GRCE_CONFIG must still hold CEs in reset to update GRCE.
        let mut grce_stale = ce_bar0(0x1fec_dff1, &GV100_NVLINK_PCE2LCE, &[0, 0], GV100_LINK_MASK);
        let mut delays = 0;
        reset_and_configure_gv100_ce_pce2lce(
            &mut grce_stale,
            &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX],
            |_| delays += 1,
        )
        .unwrap();
        assert_eq!(delays, 2);
        assert_eq!(read_ce_map(&grce_stale).1, GV100_NVLINK_GRCE);
    }

    #[test]
    fn gv100_minion_boot_dlcmd_token_and_hshub_match_stock_v100() {
        let mut regs = MinionBar0::new(GV100_LINK_MASK);
        let mut hdr = [0u8; 44];
        hdr[0..4].copy_from_slice(&0u32.to_le_bytes());
        hdr[4..8].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&0x200u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[20..24].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[24..28].copy_from_slice(&0x100u32.to_le_bytes());
        let ucode = [0xaa_u8; 0x300];

        let rep = boot_minion_and_init_links(&mut regs, &hdr, &ucode, |_| {});
        assert!(rep.minion_booted);
        assert_eq!(rep.dlcmd_ok_mask, 0x3f);
        assert!(send_dlcmd(&mut regs, 0, DLCMD_INITPLL, |_| {}));
        assert_eq!(
            regs.0
                .writes
                .iter()
                .filter(|&&(off, _)| (MINION_DL_CMD_BASE..MINION_DL_CMD_BASE + 24).contains(&off))
                .count(),
            1
        );

        let tok = make_discovery_token(0x0000_b300, 4);
        assert_eq!(parse_discovery_token(tok), Some((0x0000_b300, 4)));
        let base3 = DLPL_BASE + 3 * LINK_STRIDE;
        regs.0
            .set(base3 + DLPL_RX_AN0_RDATA0, tok as u32)
            .set(base3 + DLPL_RX_AN0_RDATA1, (tok >> 32) as u32);
        assert_eq!(read_discovery_token(&mut regs, 3, |_| {}), Some(tok));

        // Stock b2:00.0 active NV2: peer 3 uses links 3 & 5 (mask 0x28).
        let (c0, c1, c2) = program_hshub_peer(&mut regs, 3, (1 << 3) | (1 << 5));
        assert_eq!(c0, 0xfff7_0000);
        assert_eq!(c1, 0x2800_0000);
        assert_eq!(c2, 0x0000_0000);

        clear_hshub_peer(&mut regs, 3);
        assert_eq!(regs.0.get(HSHUB_CONFIG0), HSHUB_CONFIG0_ALL_PCIE);
        assert_eq!(regs.0.get(HSHUB_CONFIG1), 0);
    }

    #[test]
    fn gv100_ce_pce2lce_matches_580_sequence() {
        let mut regs = MockBar0::new();
        configure_gv100_ce_pce2lce(&mut regs).unwrap();
        assert_eq!(regs.writes.len(), 24);
        assert_eq!(regs.writes[0], (0x10_4204, 0x40));
        assert_eq!(regs.writes[1], (0x10_4200, 0xc242));
        assert_eq!(regs.writes[2], (0x10_4414, 0xa));
        assert_eq!(regs.writes[10], (0x10_4814, 0xa));
        assert_eq!(
            &regs.writes[11..],
            &[
                (0x10_4034, 0),
                (0x10_4038, 0),
                (0x10_4040, 2),
                (0x10_4044, 3),
                (0x10_4048, 4),
                (0x10_404c, 4),
                (0x10_4050, 5),
                (0x10_4054, 5),
                (0x10_4058, 6),
                (0x10_405c, 7),
                (0x10_4060, 3),
                (0x10_4034, 0x4000_0004),
                (0x10_4038, 0x4000_0005),
            ]
        );

        // Failed GRCE0 write must return Err rather than claiming target exposure mask.
        let mut fail_grce0 = MockBar0::new();
        fail_grce0.fail_writes(CE_GRCE_CONFIG_0, NvStatus(0x25));
        assert!(configure_gv100_ce_pce2lce(&mut fail_grce0).is_err());
        assert!(configure_gv100_ce_pce2lce_for_topology(
            &mut fail_grce0,
            &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX],
        )
        .is_err());
    }

    #[test]
    fn gv100_pce2lce_topology_table_matches_580_dat_00f8f4a0() {
        // PCIe-only (NVLink fused off) selects entry 0: expose_ce_mask=0x0f, dedicated GRCEs.
        let pcie = select_gv100_pce2lce_topology(true, 0, 0, 0);
        assert_eq!(pcie.expose_ce_mask, 0x0f);
        assert_eq!(pcie.grce_config, [0, 0]);
        assert_eq!(pcie.pce2lce[1], 2);
        assert_eq!(pcie.pce2lce[2], 3);

        // 2 sysmem links, 2 peers x 2 links selects entry 1: expose_ce_mask=0x3f.
        let e1 = select_gv100_pce2lce_topology(false, 2, 2, 2);
        assert_eq!(e1.expose_ce_mask, 0x3f);
        assert_eq!(e1.grce_config, [CE_GRCE_SHARED | 2, CE_GRCE_SHARED | 3]);

        // 4-GPU all-to-all NV2 mesh (3 peers x 2 links) selects stock entry 11:
        // expose_ce_mask=0x7f, LCE 4/5/6 each backed by 2 PCEs, GRCE0 dedicated on PCE 8.
        let mesh4 = select_gv100_pce2lce_topology(false, 0, 2, 3);
        assert_eq!(mesh4.expose_ce_mask, 0x7f);
        assert_eq!(mesh4.pce2lce, [2, 3, 4, 4, 5, 5, 6, 6, 0]);
        assert_eq!(mesh4.grce_config, [0, CE_GRCE_SHARED]);

        // 8-GPU DGX-1 cube (4 peers x 2 links) selects stock entry 13: expose_ce_mask=0xff.
        let sxm8 = select_gv100_pce2lce_topology(false, 0, 2, 4);
        assert_eq!(sxm8.expose_ce_mask, 0xff);

        // Dual-V100 NV2 (1 peer x 2 links) selects stock entry 5: expose_ce_mask=0x1f.
        let nv2_2gpu = select_gv100_pce2lce_topology(false, 0, 2, 1);
        assert_eq!(nv2_2gpu.expose_ce_mask, 0x1f);
        assert_eq!(nv2_2gpu.pce2lce, [2, 3, 4, 4, 0, 1, 0xf, 0xf, 0xf]);

        // Dual-GPU NV3 (1 peer x 3 links, Quadro GV100 `DAT_00f8f4a0[6]`): entry 6.
        let nv3 = select_gv100_pce2lce_topology_for_links(0x3f, 0, 3, 1);
        assert_eq!(nv3.pce2lce, [2, 3, 4, 4, 4, 5, 5, 0, 1]);
        assert_eq!(nv3.grce_config, [0, 0]);
        assert_eq!(nv3.expose_ce_mask, 0x3f);

        // Dual-GPU NV4 (1 peer x 4 links, Quadro GV100 HB `DAT_00f8f4a0[7]`): entry 7.
        let nv4 = select_gv100_pce2lce_topology_for_links(0x3f, 0, 4, 1);
        assert_eq!(nv4.pce2lce, [2, 2, 3, 4, 4, 4, 4, 5, 5]);
        assert_eq!(nv4.grce_config, [CE_GRCE_SHARED | 2, CE_GRCE_SHARED | 3]);
        assert_eq!(nv4.expose_ce_mask, 0x3f);

        // Dual-V100 NV6 (1 peer x 6 links, #165) selects stock entry 8: LCE 4 backed by 5 PCEs.
        let nv6 = select_gv100_pce2lce_topology(false, 0, 6, 1);
        assert_eq!(nv6.pce2lce, [2, 3, 4, 4, 4, 4, 4, 5, 5]);
        assert_eq!(nv6.grce_config, [CE_GRCE_SHARED | 5, CE_GRCE_SHARED | 3]);
        assert_eq!(nv6.expose_ce_mask, 0x3f);

        // 2-link Quadro GV100 HB bridge (`0x03` / `0x30`, healthy 2-link OR degraded 1-link):
        // selects entry 6 (`DAT_00f8f4a0[5]`, dedicated GRCE0/1, LCE4 2-PCE, `expose = 0x1f`)
        // and never upgrades to 8-CE SXM2 entry 4.
        for (mask, max_links) in [(0x03u8, 2u32), (0x30, 2), (0x03, 1), (0x02, 1)] {
            let nv2 = select_gv100_pce2lce_topology_for_links(mask, 0, max_links, 1);
            assert_eq!(nv2.pce2lce, [2, 3, 4, 4, 0, 1, 0xf, 0xf, 0xf]);
            assert_eq!(nv2.grce_config, [0, 0]);
            assert_eq!(nv2.expose_ce_mask, 0x1f);
        }

        // Initial upfront topology tracks discovered link count (0 -> PCIe, 1..=2 -> NV2, 3..=6 -> SXM2).
        assert_eq!(initial_gv100_pce2lce_topology(0x00).expose_ce_mask, 0x0f);
        assert_eq!(initial_gv100_pce2lce_topology(0x01).expose_ce_mask, 0x1f);
        assert_eq!(initial_gv100_pce2lce_topology(0x03).expose_ce_mask, 0x1f);
        assert_eq!(initial_gv100_pce2lce_topology(0x30).expose_ce_mask, 0x1f);
        assert_eq!(initial_gv100_pce2lce_topology(0x3f).expose_ce_mask, 0xff);
    }

    /// Builds a minimal R580 GV100 IOCTRL discovery table (`_nv047224rm`) with DLPL records
    /// for every link bit set in `link_mask`.
    fn mock_ioctrl_discovery(link_mask: u8) -> [u32; 32] {
        let mut tbl = [0u32; 32];
        // Header record: device = 1 (IOCTRL), tableSize filled at tbl[1][29:24].
        tbl[0] = 0x8020_0005;
        let mut idx = 2usize;
        for link in 0..6u32 {
            if (link_mask & (1u8 << link)) != 0 {
                // CONFIG (entry=1, dev=0x0b DLPL, id=link, chain=1) + DATA1 (entry=2, chain=0).
                tbl[idx] = 0x8020_0001 | (IOCTRL_DISCOVERY_DEVICE_DLPL << 2) | (link << 8);
                tbl[idx + 1] = (DLPL_BASE + link * LINK_STRIDE) | 0x02;
                idx += 2;
            }
        }
        tbl[1] = ((idx as u32) << 24) | 0x00a0_0ffe;
        tbl
    }

    #[test]
    fn gv100_ptop_ioctrl_discovery_and_pll_master_gating() {
        // Real Quadro GV100 PTOP chain (ENUM -> TYPE_ENUM=0x12 -> DATA priBase=0xa00000) + 6 DLPLs.
        let mut q = MockBar0::new();
        seed_ptop_sxm(&mut q);
        seed_ioctrl(&mut q, 0x3f);
        assert_eq!(
            gv100_find_ioctrl_pri_base(&mut q),
            PtopIoctrlLookup::Found(IOCTRL_BASE)
        );
        assert_eq!(gv100_discovered_nvlink_mask(&mut q), 0x3f);

        // PRI fault on the IOCTRL record's ENUM word alone must reject the entire scan (never
        // allow the remaining TYPE + DATA words to return `Found(IOCTRL_BASE)`).
        q.set(PTOP_DEVICE_INFO_BASE + 39 * 4, 0xbadf_5000);
        assert_eq!(
            gv100_find_ioctrl_pri_base(&mut q),
            PtopIoctrlLookup::Faulted
        );
        assert_eq!(gv100_discovered_nvlink_mask(&mut q), 0x00);
        q.set(PTOP_DEVICE_INFO_BASE + 39 * 4, 0x800b_320e);

        // `_nv038017rm` init-disabled links (`IOCTRL+0x148` bits [21:16]) mask off disabled links.
        q.set(IOCTRL_DISABLE_RESET, 0x003c_0000);
        assert_eq!(gv100_discovered_nvlink_mask(&mut q), 0x03);
        // PRI fault reading `IOCTRL_DISABLE_RESET` (`0xbad...` or `u32::MAX`) must fail closed.
        q.set(IOCTRL_DISABLE_RESET, 0xbadf_5040);
        assert_eq!(gv100_discovered_nvlink_mask(&mut q), 0x00);
        q.set(IOCTRL_DISABLE_RESET, u32::MAX);
        assert_eq!(gv100_discovered_nvlink_mask(&mut q), 0x00);
        q.set(IOCTRL_DISABLE_RESET, 0);

        // `gv100_ce_topo_key` includes `grce_config` so entries with identical `pce2lce` still differ.
        let k_ded = gv100_ce_topo_key(&GV100_NVLINK_PCE2LCE, &[0, 0]);
        let k_shr = gv100_ce_topo_key(&GV100_NVLINK_PCE2LCE, &GV100_NVLINK_GRCE);
        assert_ne!(k_ded, k_shr);
        assert_ne!(k_shr, u64::MAX);
        assert_eq!(
            k_shr,
            GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX].topo_key()
        );

        // Omitted DLPL entries in IOCTRL discovery table yield partial mask directly.
        seed_ioctrl(&mut q, 0x30);
        assert_eq!(gv100_discovered_nvlink_mask(&mut q), 0x30);

        // IOCTRL in reset (`0xbadf3000`) or absent fails closed to 0.
        q.set(IOCTRL_BASE, 0xbadf_3000);
        assert_eq!(gv100_discovered_nvlink_mask(&mut q), 0x00);

        // PTOP populated without IOCTRL (e.g. PCIe-only V100 / TITAN V) fails closed to 0.
        let mut pcie = MockBar0::new();
        seed_ptop_pcie(&mut pcie);
        seed_ioctrl(&mut pcie, 0x3f);
        assert_eq!(
            gv100_find_ioctrl_pri_base(&mut pcie),
            PtopIoctrlLookup::Absent
        );
        assert_eq!(gv100_discovered_nvlink_mask(&mut pcie), 0x00);

        // PLL master gating: only masters 0/2/4 covering at least one discovered link.
        assert!(!gv100_pll_master_needed(0x00, 0));
        assert!(gv100_pll_master_needed(0x03, 0));
        assert!(!gv100_pll_master_needed(0x03, 2));
        assert!(!gv100_pll_master_needed(0x03, 4));
        assert!(gv100_pll_master_needed(0x02, 0));
        assert!(gv100_pll_master_needed(0x30, 4));
        assert!(!gv100_pll_master_needed(0x30, 0));
        assert!(!gv100_pll_master_needed(0x3f, 1));
        assert!(!gv100_pll_master_needed(0x3f, 3));
        assert!(!gv100_pll_master_needed(0x3f, 5));
    }

    #[test]
    fn gv100_zero_link_and_two_link_boot_skip_fused_off_links() {
        fn touched_masks(bar0: &MockBar0) -> (u8, u8, u8, u8) {
            let (mut cg, mut dlpl, mut dlcmd, mut ptrim) = (0u8, 0u8, 0u8, 0u8);
            for offset in bar0
                .reads
                .iter()
                .copied()
                .chain(bar0.writes.iter().map(|&(o, _)| o))
            {
                if (IOCTRL_LINK_CG_BASE..IOCTRL_LINK_CG_BASE + 6 * IOCTRL_LINK_CG_STRIDE)
                    .contains(&offset)
                {
                    cg |= 1u8 << ((offset - IOCTRL_LINK_CG_BASE) / IOCTRL_LINK_CG_STRIDE);
                } else if (DLPL_BASE..DLPL_BASE + 6 * LINK_STRIDE).contains(&offset) {
                    dlpl |= 1u8 << ((offset - DLPL_BASE) / LINK_STRIDE);
                } else if (MINION_DL_CMD_BASE..MINION_DL_CMD_BASE + 24).contains(&offset) {
                    dlcmd |= 1u8 << ((offset - MINION_DL_CMD_BASE) / 4);
                } else if (PTRIM_SYS_NVLINK_LINK_CLK_BASE
                    ..PTRIM_SYS_NVLINK_LINK_CLK_BASE + 6 * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE)
                    .contains(&offset)
                {
                    ptrim |= 1u8
                        << ((offset - PTRIM_SYS_NVLINK_LINK_CLK_BASE)
                            / PTRIM_SYS_NVLINK_LINK_CLK_STRIDE);
                }
            }
            (cg, dlpl, dlcmd, ptrim)
        }

        let mut hdr = [0u8; 44];
        hdr[4..8].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&0x200u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[20..24].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[24..28].copy_from_slice(&0x100u32.to_le_bytes());
        let ucode = [0xaa_u8; 0x300];

        // 0-link TITAN V / PCIe V100: MINION never boots, 0 writes anywhere.
        let mut titan_v = MinionBar0::new(0x00);
        init_ioctrl_pre_minion_masked(&mut titan_v, 0);
        assert!(titan_v.0.writes.is_empty());
        let rep0 = boot_minion_and_init_links(&mut titan_v, &hdr, &ucode, |_| {});
        assert!(!rep0.minion_booted);
        assert_eq!(rep0.dlcmd_ok_mask, 0);
        assert!(titan_v.0.writes.is_empty());
        assert_eq!(touched_masks(&titan_v.0), (0, 0, 0, 0));
        assert_eq!(titan_v.0.get(IOCTRL_RESET), 0);

        // Partial-link masks (links 0..1, links 4..5, odd-only link 1) and full 6-link mask:
        // verify per-link masking, stock `_nv021147rm` `PTOP_NVLINK_REFCLK_CFG`, and `_nv038406rm`
        // PLL-master reset release for odd-only masks.
        for (expected_mask, expected_reset_mask, expected_refclk) in [
            (0x03u8, 0x03u32, 0x0411u32),
            (0x30u8, 0x30u32, 0x1014u32),
            (0x02u8, 0x03u32, 0x0411u32),
            (0x3fu8, 0x3fu32, 0x1c17u32),
        ] {
            let mut gv100 = MinionBar0::new(expected_mask);
            let rep = boot_minion_and_init_links(&mut gv100, &hdr, &ucode, |_| {});
            assert!(rep.minion_booted);
            assert_eq!(rep.dlcmd_ok_mask, expected_mask);
            let (cg, dlpl, dlcmd, _) = touched_masks(&gv100.0);
            assert_eq!(cg, expected_mask);
            assert_eq!(dlpl, expected_mask);
            assert_eq!(dlcmd, 1u8 << expected_mask.trailing_zeros());
            assert_eq!(gv100.0.get(IOCTRL_RESET), expected_reset_mask << 8);
            assert_eq!(
                gv100.0.get(IOCTRL_DEBUG_RESET),
                0x8000_0000 | u32::from(expected_mask)
            );
            assert_eq!(gv100.0.get(IOCTRL_DISABLE_RESET), 0);

            assert!(enable_nvlink_refclk_masked(
                &mut gv100,
                expected_mask,
                |_| {}
            ));
            assert_eq!(touched_masks(&gv100.0).3, expected_mask);
            assert_eq!(gv100.0.get(PTOP_NVLINK_REFCLK_CFG), expected_refclk);
        }
    }

    #[test]
    fn enable_nvlink_refclk_masked_skips_writes_on_faulted_refclk_read() {
        // Error return from PTOP_NVLINK_REFCLK_CFG must fail closed without touching any PLL bits.
        let mut err_regs = MockBar0::new();
        err_regs.fail_reads(PTOP_NVLINK_REFCLK_CFG, NvStatus(0x25));
        assert!(!enable_nvlink_refclk_masked(&mut err_regs, 0x03, |_| {}));
        assert!(err_regs.writes.is_empty());

        // PRI fault words (`u32::MAX` and `0xbad*`) on PTOP_NVLINK_REFCLK_CFG must also skip writes.
        for bad in [u32::MAX, 0xbadf_0001] {
            let mut bad_regs = MockBar0::new();
            bad_regs.set(PTOP_NVLINK_REFCLK_CFG, bad);
            assert!(!enable_nvlink_refclk_masked(&mut bad_regs, 0x03, |_| {}));
            assert!(bad_regs.writes.is_empty());
        }

        // Faulted PTRIM_SYS_NVLINK_PLL_CTRL read also skips all writes.
        let mut bad_ctrl = MockBar0::new();
        bad_ctrl.set(PTRIM_SYS_NVLINK_PLL_CTRL, u32::MAX);
        assert!(!enable_nvlink_refclk_masked(&mut bad_ctrl, 0x03, |_| {}));
        assert!(bad_ctrl.writes.is_empty());

        // Zero-mask path remains write-free and succeeds.
        let mut zero_regs = MockBar0::new();
        assert!(enable_nvlink_refclk_masked(&mut zero_regs, 0x00, |_| {}));
        assert!(zero_regs.writes.is_empty());

        // Dropped write on PLL_CTRL, REFCLK_CFG, or per-link clock select must fail closed even
        // when the status register reads idle (0).
        let mut ro_pll = MockBar0::new();
        ro_pll
            .set(PTRIM_SYS_NVLINK_PLL_CTRL, 0)
            .set_read_only(PTRIM_SYS_NVLINK_PLL_CTRL);
        assert!(!enable_nvlink_refclk_masked(&mut ro_pll, 0x03, |_| {}));

        let mut ro_refclk = MockBar0::new();
        ro_refclk
            .set(PTOP_NVLINK_REFCLK_CFG, 0)
            .set_read_only(PTOP_NVLINK_REFCLK_CFG);
        assert!(!enable_nvlink_refclk_masked(&mut ro_refclk, 0x03, |_| {}));

        let mut ro_clk = MockBar0::new();
        ro_clk
            .set(PTRIM_SYS_NVLINK_LINK_CLK_BASE, 1)
            .set_read_only(PTRIM_SYS_NVLINK_LINK_CLK_BASE);
        assert!(!enable_nvlink_refclk_masked(&mut ro_clk, 0x03, |_| {}));

        // Valid reads succeed and write only the selected PLL pair (pair 0 for links 0..=1).
        let mut ok_regs = MockBar0::new();
        assert!(enable_nvlink_refclk_masked(&mut ok_regs, 0x03, |_| {}));
        assert_eq!(ok_regs.get(PTOP_NVLINK_REFCLK_CFG), 0x0411);
    }

    #[test]
    fn prebond_selects_nv2_for_two_link_and_skips_zero_link() {
        let pcie = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];
        // 0-link TITAN V / PCIe V100: prebond must do nothing.
        let mut zero = ce_bar0(0x4200_1120, &pcie.pce2lce, &[0, 0], 0x00);
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut zero),
            Gv100CePrebondOutcome::Unchanged
        );
        assert!(zero.writes.is_empty());

        // 2-link fused board: prebond programs entry 5 (dedicated GRCEs, LCE4 2-PCE).
        let mut two = ce_bar0(
            0x4200_1120,
            &pcie.pce2lce,
            &[CE_GRCE_SHARED | 4, CE_GRCE_SHARED | 5],
            0x03,
        );
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut two),
            Gv100CePrebondOutcome::Prebonded
        );
        assert_eq!(
            read_ce_map(&two),
            (
                GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DUAL_NV2_IDX].pce2lce,
                [0, 0]
            )
        );

        // Prebond write/verification failures must never claim `Prebonded`: a one-shot GRCE1 clear
        // failure repairs to the verified 1:1 default map (`RepairedDefault`), while a persistent
        // write failure returns `Failed` so the caller aborts before enabling CEs.
        let mut repaired = ce_bar0(0x4200_1120, &pcie.pce2lce, &[0, 0], 0x3f);
        repaired.push_write_err(CE_GRCE_CONFIG_1, NvStatus(0x25));
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut repaired),
            Gv100CePrebondOutcome::RepairedDefault
        );
        assert_eq!(
            read_ce_map(&repaired),
            (GV100_DEFAULT_PCE2LCE, GV100_DEFAULT_GRCE)
        );

        let mut failed = ce_bar0(0x4200_1120, &pcie.pce2lce, &[0, 0], 0x3f);
        fail_ce_map_writes(&mut failed, NvStatus(0x25));
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut failed),
            Gv100CePrebondOutcome::Failed
        );

        // Reopen barrier (`repair_unconfirmed_gv100_ce_map`): repairs partial maps in reset even
        // when NVLink discovery is 0, and fails closed if writes cannot verify.
        let mut partial_reopen = ce_bar0(0x4200_1120, &[0, 1, 2, 3, 4, 5, 6, 7, 3], &[0, 0], 0x00);
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut partial_reopen),
            Gv100CePrebondOutcome::Unchanged
        );
        assert!(repair_unconfirmed_gv100_ce_map(&mut partial_reopen, |_| {}));
        assert_eq!(
            read_ce_map(&partial_reopen),
            (GV100_DEFAULT_PCE2LCE, GV100_DEFAULT_GRCE)
        );
        assert_eq!(partial_reopen.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE, 0);

        let mut stuck_reopen = ce_bar0(0x4200_1120, &[0, 1, 2, 3, 4, 5, 6, 7, 3], &[0, 0], 0x00);
        fail_ce_map_writes(&mut stuck_reopen, NvStatus(0x25));
        assert!(!repair_unconfirmed_gv100_ce_map(&mut stuck_reopen, |_| {}));

        // BOOT0 read failure or PRI fault (`u32::MAX`, `0xbad*`, `0`) must fail closed so the
        // reopen barrier stays latched instead of mistaking a fault for a non-GV100 chip.
        let mut boot0_err = MockBar0::new().with_default(0x4200_1120);
        boot0_err.fail_reads(0, NvStatus(0x25));
        assert!(!repair_unconfirmed_gv100_ce_map(&mut boot0_err, |_| {}));
        for bad_boot0 in [u32::MAX, 0xbadf_5000, 0] {
            let mut bar0 = MockBar0::new().with_default(0x4200_1120);
            bar0.set(0, bad_boot0);
            assert!(!repair_unconfirmed_gv100_ce_map(&mut bar0, |_| {}));
        }
        // Valid non-GV100 chip ID (e.g. GP100 0x1300_00a1) returns true cleanly.
        let mut gp100 = MockBar0::new().with_default(0x4200_1120);
        gp100.set(0, 0x1300_00a1);
        assert!(repair_unconfirmed_gv100_ce_map(&mut gp100, |_| {}));
    }

    #[test]
    fn faulted_ptop_ioctrl_and_pce_registers_fail_closed() {
        let nv2 = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DUAL_NV2_IDX];
        let pcie = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];
        let def_nvlink = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX];

        // Thread 8: PTOP returning PRI faults must return Faulted and reject fixed IOCTRL fallback.
        let mut ptop_fault = ce_bar0(0x1fec_dff1, &nv2.pce2lce, &nv2.grce_config, 0x3f);
        ptop_fault.set(PTOP_DEVICE_INFO_BASE, 0xbadf_5000);
        assert_eq!(
            gv100_find_ioctrl_pri_base(&mut ptop_fault),
            PtopIoctrlLookup::Faulted
        );
        assert_eq!(gv100_discovered_nvlink_mask(&mut ptop_fault), 0);

        // Thread 7: Faulted IOCTRL entry mid-table must reject the entire scan (not return link 0).
        let mut ioctrl_fault = ce_bar0(0x1fec_dff1, &nv2.pce2lce, &nv2.grce_config, 0x03);
        ioctrl_fault.set(IOCTRL_BASE + 5 * 4, 0xbadf_1234);
        assert_eq!(
            gv100_discover_ioctrl_links(&mut ioctrl_fault, IOCTRL_BASE),
            0
        );

        // Thread 9: u32::MAX on PCE6 must NOT match entry 5's 0xf.
        let mut pce_fault = ce_bar0(0x1fec_dff1, &nv2.pce2lce, &nv2.grce_config, 0);
        pce_fault.set(CE_PCE2LCE_CONFIG_BASE + 6 * 4, u32::MAX);
        assert!(!gv100_pce2lce_matches(&mut pce_fault, nv2));

        // Thread 4: PMC_ENABLE == u32::MAX and failed writes must return Err.
        let mut pmc_fault = ce_bar0(u32::MAX, &pcie.pce2lce, &pcie.grce_config, 0);
        assert!(reset_and_configure_gv100_ce_pce2lce(&mut pmc_fault, def_nvlink, |_| {}).is_err());

        let mut write_fault = ce_bar0(0x1fec_dff1, &pcie.pce2lce, &pcie.grce_config, 0);
        write_fault.fail_writes(PMC_ENABLE, NvStatus(0x0f));
        assert!(
            reset_and_configure_gv100_ce_pce2lce(&mut write_fault, def_nvlink, |_| {}).is_err()
        );

        // Bonded map probe returns NotBonded only for confirmed PCIe Table[0] or 1:1 default,
        // BondedNvlink for Table[1..], PartialOrUnknown for partial/interrupted maps, and Unreadable on PRI faults.
        let mut pcie_only = ce_bar0(0x1fec_dff1, &pcie.pce2lce, &pcie.grce_config, 0);
        assert_eq!(
            gv100_ce_probe_bonded_map(&mut pcie_only),
            Gv100CeMapProbe::NotBonded
        );
        seed_ce_map(
            &mut pcie_only,
            0x1fec_dff1,
            &GV100_DEFAULT_PCE2LCE,
            &GV100_DEFAULT_GRCE,
        );
        assert_eq!(
            gv100_ce_probe_bonded_map(&mut pcie_only),
            Gv100CeMapProbe::NotBonded
        );
        // Partial map (dropped PCE8 restore: [0..7, 3]) or bonded map with cleared GRCE must NOT be NotBonded.
        seed_ce_map(
            &mut pcie_only,
            0x1fec_dff1,
            &[0, 1, 2, 3, 4, 5, 6, 7, 3],
            &[0, 0],
        );
        assert_eq!(
            gv100_ce_probe_bonded_map(&mut pcie_only),
            Gv100CeMapProbe::PartialOrUnknown
        );
        seed_ce_map(&mut pcie_only, 0x1fec_dff1, &def_nvlink.pce2lce, &[0, 0]);
        assert_eq!(
            gv100_ce_probe_bonded_map(&mut pcie_only),
            Gv100CeMapProbe::PartialOrUnknown
        );
        seed_ce_map(
            &mut pcie_only,
            0x1fec_dff1,
            &def_nvlink.pce2lce,
            &def_nvlink.grce_config,
        );
        assert_eq!(
            gv100_ce_probe_bonded_map(&mut pcie_only),
            Gv100CeMapProbe::BondedNvlink
        );
        pcie_only.set(CE_PCE2LCE_CONFIG_BASE, 0xbadf_5040);
        assert_eq!(
            gv100_ce_probe_bonded_map(&mut pcie_only),
            Gv100CeMapProbe::Unreadable
        );
    }

    #[test]
    fn ce_reset_requires_disable_readback_and_recovers_before_reenable() {
        let pcie = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];
        let def_nvlink = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX];

        // 1. Disable write ignored -> PMC still has CE bits set -> abort before any map write.
        let mut stuck_pmc = ce_bar0(0x1fec_dff1, &pcie.pce2lce, &pcie.grce_config, 0);
        stuck_pmc.set_read_only(PMC_ENABLE);
        assert!(reset_and_configure_gv100_ce_pce2lce(&mut stuck_pmc, def_nvlink, |_| {}).is_err());
        assert_eq!(
            stuck_pmc
                .writes
                .iter()
                .filter(|&&(off, _)| is_ce_map_reg(off))
                .count(),
            0
        );

        // 2. Mid-write PCE fault -> leaves CE0..CE8 held in reset (never releases unconfirmed map).
        let mut mid_fault = ce_bar0(0x1fec_dff1, &pcie.pce2lce, &pcie.grce_config, 0);
        mid_fault.fail_writes(CE_PCE2LCE_CONFIG_BASE + 12, NvStatus(0x25));
        assert!(reset_and_configure_gv100_ce_pce2lce(&mut mid_fault, def_nvlink, |_| {}).is_err());
        assert_eq!(mid_fault.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE, 0);
        assert_ce_map_writes_in_reset(&mid_fault, 0x1fec_dff1);

        // 3. Post-enable CE_PCE_OPT failure returns Err while leaving the verified map intact.
        let mut opt_fail = ce_bar0(0x1fec_dff1, &pcie.pce2lce, &pcie.grce_config, 0);
        opt_fail.push_write_err(CE_PCE_OPT, NvStatus(0x25));
        assert!(reset_and_configure_gv100_ce_pce2lce(&mut opt_fail, def_nvlink, |_| {}).is_err());
        assert_ce_map_writes_in_reset(&opt_fail, 0x1fec_dff1);
        assert_eq!(
            opt_fail.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE,
            PMC_ENABLE_ALL_CE
        );
        assert!(gv100_pce2lce_matches(&mut opt_fail, def_nvlink));

        // 4. Reset-guarded default restore holds CEs in reset during every map write and releases after verify.
        let entry_pmc = opt_fail.get(PMC_ENABLE);
        opt_fail.clear_logs();
        assert!(reset_and_restore_gv100_ce_pce2lce_default(
            &mut opt_fail,
            Gv100CeRestoreMode::PreserveCurrent,
            |_| {}
        ));
        assert_ce_map_writes_in_reset(&opt_fail, entry_pmc);
        assert_eq!(
            read_ce_map(&opt_fail),
            (GV100_DEFAULT_PCE2LCE, GV100_DEFAULT_GRCE)
        );
        assert_eq!(opt_fail.get(PMC_ENABLE), 0x1fec_dff1);

        // 5. When default readback fails in reset, CEs remain held in reset and restore returns false.
        seed_ce_map(
            &mut opt_fail,
            0x1fec_dff1,
            &def_nvlink.pce2lce,
            &def_nvlink.grce_config,
        );
        opt_fail.clear_logs();
        opt_fail.set_read_only(CE_PCE2LCE_CONFIG_BASE + 32);
        assert!(!reset_and_restore_gv100_ce_pce2lce_default(
            &mut opt_fail,
            Gv100CeRestoreMode::EnableAll,
            |_| {}
        ));
        assert_ce_map_writes_in_reset(&opt_fail, 0x1fec_dff1);
        assert_eq!(opt_fail.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE, 0);

        // 6. Retry with RestoreCeBits restores the retained CE bits even though hardware is in reset.
        opt_fail
            .read_only_regs
            .remove(&(CE_PCE2LCE_CONFIG_BASE + 32));
        let reset_pmc = opt_fail.get(PMC_ENABLE);
        opt_fail.clear_logs();
        let saved_subset = (1u32 << 6) | (1u32 << 9);
        assert!(reset_and_restore_gv100_ce_pce2lce_default(
            &mut opt_fail,
            Gv100CeRestoreMode::RestoreCeBits(saved_subset),
            |_| {}
        ));
        assert_ce_map_writes_in_reset(&opt_fail, reset_pmc);
        assert_eq!(read_ce_map(&opt_fail).0, GV100_DEFAULT_PCE2LCE);
        assert_eq!(opt_fail.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE, saved_subset);
        assert_eq!(
            opt_fail.get(PMC_ENABLE) & !PMC_ENABLE_ALL_CE,
            0x1fec_dff1 & !PMC_ENABLE_ALL_CE
        );
    }

    #[test]
    fn reset_and_configure_releases_retained_ce_reset_on_matching_retry() {
        let target = select_gv100_pce2lce_topology(false, 0, 2, 3);
        let mut regs = ce_bar0(
            PMC_ENABLE_ALL_CE,
            &GV100_DEFAULT_PCE2LCE,
            &GV100_DEFAULT_GRCE,
            0,
        );
        set_ce_map_read_only(&mut regs, true);
        // Attempt 1: map writes dropped -> fails verification and leaves CEs held in reset.
        assert!(reset_and_configure_gv100_ce_pce2lce(&mut regs, target, |_| {}).is_err());
        assert_eq!(regs.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE, 0);

        // Suppose the map now matches while CEs remain held in reset: a retry must release
        // CE reset and confirm PMC_ENABLE readback before returning Ok.
        set_ce_map_read_only(&mut regs, false);
        let cur_pmc = regs.get(PMC_ENABLE);
        seed_ce_map(&mut regs, cur_pmc, &target.pce2lce, &target.grce_config);

        // If PMC_ENABLE release fails to stick, the retry must report Err.
        regs.set_read_only(PMC_ENABLE);
        assert!(reset_and_configure_gv100_ce_pce2lce(&mut regs, target, |_| {}).is_err());
        assert_eq!(regs.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE, 0);

        // Once PMC_ENABLE release sticks, the retry releases CE reset and succeeds.
        regs.read_only_regs.remove(&PMC_ENABLE);
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut regs, target, |_| {}),
            Ok(target.expose_ce_mask)
        );
        assert_eq!(regs.get(PMC_ENABLE) & PMC_ENABLE_ALL_CE, PMC_ENABLE_ALL_CE);
    }

    #[test]
    fn reset_and_restore_default_zero_ce_verifies_exact_pmc_word_without_writes() {
        for mode in [
            Gv100CeRestoreMode::PreserveCurrent,
            Gv100CeRestoreMode::RestoreCeBits(0),
        ] {
            // Matching zero-CE word stays write-free on PMC_ENABLE and succeeds.
            let mut ok_regs = ce_bar0(0x1000, &GV100_NVLINK_PCE2LCE, &GV100_NVLINK_GRCE, 0);
            let mut delays = 0;
            assert!(reset_and_restore_gv100_ce_pce2lce_default(
                &mut ok_regs,
                mode,
                |_| delays += 1,
            ));
            assert!(ok_regs.writes_to(PMC_ENABLE).is_empty());
            assert_eq!(delays, 0);
            assert_eq!(
                read_ce_map(&ok_regs),
                (GV100_DEFAULT_PCE2LCE, GV100_DEFAULT_GRCE)
            );

            // Drifted final PMC_ENABLE word (e.g. non-CE bits dropped to 0) must fail exact verification.
            let mut drift_regs = ce_bar0(0x1000, &GV100_NVLINK_PCE2LCE, &GV100_NVLINK_GRCE, 0);
            drift_regs.push_reads(PMC_ENABLE, &[0x1000, 0]);
            assert!(!reset_and_restore_gv100_ce_pce2lce_default(
                &mut drift_regs,
                mode,
                |_| {},
            ));
            assert!(drift_regs.writes_to(PMC_ENABLE).is_empty());
        }
    }

    #[test]
    fn prebond_distinguishes_ptop_fault_from_confirmed_zero_link() {
        let pcie = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];

        // 1. Confirmed zero-link board (PTOP populated without IOCTRL): write-free Unchanged.
        let mut titan = ce_bar0(0x4200_1120, &pcie.pce2lce, &[0, 0], 0);
        seed_ptop_pcie(&mut titan);
        for i in 0..32u32 {
            titan.set(IOCTRL_BASE + i * 4, 0xbadf_5040);
        }
        assert_eq!(gv100_try_discovered_nvlink_mask(&mut titan), Some(0));
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut titan),
            Gv100CePrebondOutcome::Unchanged
        );
        assert!(titan.writes.is_empty());

        // 2. One-shot PTOP fault on a warm 6-link handoff: retries discovery and prebonds.
        let mut transient = ce_bar0(0x4200_1120, &pcie.pce2lce, &[0, 0], 0x3f);
        seed_ptop_sxm(&mut transient);
        transient.push_reads(PTOP_DEVICE_INFO_BASE, &[0xbadf_5000]);
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut transient),
            Gv100CePrebondOutcome::Prebonded
        );
        assert_eq!(
            read_ce_map(&transient),
            (GV100_NVLINK_PCE2LCE, GV100_NVLINK_GRCE)
        );

        // 3. Persistent PTOP fault on a warm stock PCIe handoff: repairs to 1:1 default in reset.
        let mut persistent = ce_bar0(0x4200_1120, &pcie.pce2lce, &[0, 0], 0x3f);
        seed_ptop_sxm(&mut persistent);
        persistent.set(PTOP_DEVICE_INFO_BASE, 0xbadf_5000);
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut persistent),
            Gv100CePrebondOutcome::RepairedDefault
        );
        assert_eq!(
            read_ce_map(&persistent),
            (GV100_DEFAULT_PCE2LCE, GV100_DEFAULT_GRCE)
        );

        // 4. Persistent PTOP fault + failed default repair: fails closed before CE enable.
        let mut hard_fail = ce_bar0(0x4200_1120, &pcie.pce2lce, &[0, 0], 0x3f);
        seed_ptop_sxm(&mut hard_fail);
        hard_fail.set(PTOP_DEVICE_INFO_BASE, 0xbadf_5000);
        fail_ce_map_writes(&mut hard_fail, NvStatus(0x25));
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut hard_fail),
            Gv100CePrebondOutcome::Failed
        );
    }

    #[test]
    fn minion_boot_retries_ptop_fault_and_verifies_link_reset_and_dlpl_enable() {
        let mut hdr = [0u8; 44];
        hdr[4..8].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&0x200u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[20..24].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[24..28].copy_from_slice(&0x100u32.to_le_bytes());
        let ucode = [0xaa_u8; 0x300];

        // 1. One-shot PTOP fault during MINION boot retries discovery once and succeeds
        //    (without requiring SWCFG; safe_mask stays 0).
        let mut transient = MinionBar0::new(0x03);
        seed_ptop_sxm(&mut transient.0);
        transient
            .0
            .push_reads(PTOP_DEVICE_INFO_BASE, &[0xbadf_5000]);
        let rep = boot_minion_and_init_links(&mut transient, &hdr, &ucode, |_| {});
        assert!(rep.minion_booted);
        assert_eq!(rep.dlcmd_ok_mask, 0x03);
        assert_eq!(rep.safe_mask, 0);

        // 2. Persistent PTOP fault falls back cleanly with zero writes.
        let mut persistent = MinionBar0::new(0x03);
        seed_ptop_sxm(&mut persistent.0);
        persistent.0.set(PTOP_DEVICE_INFO_BASE, 0xbadf_5000);
        let rep_fail = boot_minion_and_init_links(&mut persistent, &hdr, &ucode, |_| {});
        assert!(!rep_fail.minion_booted);
        assert_eq!(rep_fail.discovered_mask, None);
        assert_eq!(rep_fail.dlcmd_ok_mask, 0);
        assert!(persistent.0.writes.is_empty());

        // Confirmed zero-link board returns `Some(0)` (distinct from unreadable `None`) and
        // `resolve_nvlink_boot_masks` must NOT reinstate a stale prior mask over `Some(0)`.
        let mut zero_links = MinionBar0::new(0x00);
        let rep_zero = boot_minion_and_init_links(&mut zero_links, &hdr, &ucode, |_| {});
        assert!(!rep_zero.minion_booted);
        assert_eq!(rep_zero.discovered_mask, Some(0));
        assert_eq!(
            resolve_nvlink_boot_masks(0x03, &rep_zero),
            Gv100NvlinkBootMasks {
                discovered_mask: 0,
                enabled_mask: 0,
            }
        );
        // Transient re-scan fault (`None`) preserves the verified initial discovered mask with
        // `enabled_mask == 0`.
        assert_eq!(
            resolve_nvlink_boot_masks(0x03, &rep_fail),
            Gv100NvlinkBootMasks {
                discovered_mask: 0x03,
                enabled_mask: 0,
            }
        );

        // 3. Dropped DLPL_LINK_CONFIG write on link 1 excludes link 1 from dlcmd_ok_mask while
        //    preserving the true physical discovered_mask (Some(0x03)).
        let mut dlpl_drop = MinionBar0::new(0x03);
        dlpl_drop.0.set_read_only(dlpl_base(1) + DLPL_LINK_CONFIG);
        let rep_partial = boot_minion_and_init_links(&mut dlpl_drop, &hdr, &ucode, |_| {});
        assert!(rep_partial.minion_booted);
        assert_eq!(rep_partial.discovered_mask, Some(0x03));
        assert_eq!(rep_partial.dlcmd_ok_mask, 0x01);

        // 4. Dropped IOCTRL_RESET deassert excludes all links from dlcmd_ok_mask while preserving
        //    the true physical discovered_mask (Some(0x03)).
        let mut rst_drop = MinionBar0::new(0x03);
        rst_drop.0.set_read_only(IOCTRL_RESET);
        let rep_rst = boot_minion_and_init_links(&mut rst_drop, &hdr, &ucode, |_| {});
        assert!(rep_rst.minion_booted);
        assert_eq!(rep_rst.discovered_mask, Some(0x03));
        assert_eq!(rep_rst.dlcmd_ok_mask, 0);

        // 5. Dropped IOCTRL_DEBUG_RESET clear (bit stays 1 after writing `cur & !bit`) fails
        //    pulse verification and excludes all links from dlcmd_ok_mask without releasing reset.
        let mut dbg_sticky = MinionBar0::new(0x03);
        dbg_sticky.0.set(IOCTRL_DEBUG_RESET, 0x8000_0003);
        dbg_sticky.0.set_read_only(IOCTRL_DEBUG_RESET);
        let rep_dbg = boot_minion_and_init_links(&mut dbg_sticky, &hdr, &ucode, |_| {});
        assert!(rep_dbg.minion_booted);
        assert_eq!(rep_dbg.discovered_mask, Some(0x03));
        assert_eq!(rep_dbg.dlcmd_ok_mask, 0);
        assert!(dbg_sticky.0.writes_to(IOCTRL_RESET).is_empty());
    }

    #[test]
    fn two_link_two_peer_topology_skips_single_peer_nv2_shortcut() {
        // 2-link board with 1 peer and 0 sysmem links still takes the dedicated 1-peer NV2 entry
        // [5] (expose = 0x1f), preserving degraded 1-link NV2 as well as 2-link NV2.
        let one_peer = select_gv100_pce2lce_topology_for_links(0x03, 0, 1, 1);
        assert_eq!(one_peer.expose_ce_mask, 0x1f);

        // 2-link board with 2 sysmem links and 0 peers must hit exact table row [4] instead of
        // the 1-peer NV2 shortcut [5].
        let two_sysmem = select_gv100_pce2lce_topology_for_links(0x03, 2, 0, 0);
        assert_eq!(two_sysmem, &GV100_PCE2LCE_TOPOLOGY_TABLE[4]);

        // 2-link board with 2 distinct peers (e.g. 1 link each) must NOT take the 1-peer NV2
        // shortcut; it falls through to table lookup / multi-peer fallback (expose = 0xff).
        let two_peers = select_gv100_pce2lce_topology_for_links(0x03, 0, 1, 2);
        assert_eq!(
            two_peers.expose_ce_mask,
            GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX].expose_ce_mask
        );
        assert_ne!(two_peers.expose_ce_mask, 0x1f);

        // Exact table hit for 2 peers with sysmem links is also reachable on a 2-link mask.
        let sysmem_two_peers = select_gv100_pce2lce_topology_for_links(0x03, 2, 2, 2);
        assert_eq!(sysmem_two_peers.expose_ce_mask, 0x3f);
    }

    #[test]
    fn ptop_found_zero_or_invalid_ioctrl_header_returns_none_and_retry_recovers() {
        // 1. PTOP locates IOCTRL_BASE, but header reads 0 (invalid per `_nv047224rm`): must
        //    return None instead of Some(0).
        let mut zero_hdr = MockBar0::new();
        seed_ptop_sxm(&mut zero_hdr);
        zero_hdr.set(IOCTRL_BASE, 0);
        assert_eq!(gv100_try_discovered_nvlink_mask(&mut zero_hdr), None);

        // 2. Non-IOCTRL device ID in header when PTOP located IOCTRL_BASE also returns None.
        zero_hdr.set(IOCTRL_BASE, 0x8020_0009); // device = 2 != 1
        assert_eq!(gv100_try_discovered_nvlink_mask(&mut zero_hdr), None);

        // 3. Valid IOCTRL header with no enabled DLPL links (or all disabled in IOCTRL+0x148)
        //    still returns Some(0), as does populated PTOP without an IOCTRL entry.
        seed_ioctrl(&mut zero_hdr, 0);
        assert_eq!(gv100_try_discovered_nvlink_mask(&mut zero_hdr), Some(0));
        seed_ioctrl(&mut zero_hdr, 0x03);
        zero_hdr.set(IOCTRL_DISABLE_RESET, 0x0003_0000);
        assert_eq!(gv100_try_discovered_nvlink_mask(&mut zero_hdr), Some(0));

        let mut no_ioctrl = MockBar0::new();
        seed_ptop_pcie(&mut no_ioctrl);
        assert_eq!(
            gv100_try_discovered_nvlink_mask_with_retry(&mut no_ioctrl),
            Some(0)
        );
        let reads_after_absent = no_ioctrl.reads.len();
        assert_eq!(reads_after_absent, PTOP_DEVICE_INFO_COUNT as usize);

        // 4. `gv100_try_discovered_nvlink_mask_with_retry` recovers from a one-shot PTOP fault
        //    and fails closed to None on a persistent fault.
        let mut one_shot = MockBar0::new();
        seed_ptop_sxm(&mut one_shot);
        seed_ioctrl(&mut one_shot, 0x3f);
        one_shot.push_reads(PTOP_DEVICE_INFO_BASE, &[0xbadf_5000]);
        assert_eq!(
            gv100_try_discovered_nvlink_mask_with_retry(&mut one_shot),
            Some(0x3f)
        );

        let mut persistent = MockBar0::new();
        seed_ptop_sxm(&mut persistent);
        seed_ioctrl(&mut persistent, 0x3f);
        persistent.set(PTOP_DEVICE_INFO_BASE, 0xbadf_5000);
        assert_eq!(
            gv100_try_discovered_nvlink_mask_with_retry(&mut persistent),
            None
        );
    }

    #[test]
    fn failed_reset_source_reads_abort_before_writing_ioctrl_resets() {
        let mut hdr = [0u8; 44];
        hdr[4..8].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&0x200u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[20..24].copy_from_slice(&0x100u32.to_le_bytes());
        hdr[24..28].copy_from_slice(&0x100u32.to_le_bytes());
        let ucode = [0xaa_u8; 0x300];

        // 1. Failed IOCTRL_DEBUG_RESET read must abort BEFORE writing IOCTRL_DEBUG_RESET or
        //    IOCTRL_RESET, never releasing reset on unselected links via 0xffff_ffff.
        let mut dbg_fail = MockBar0::new();
        dbg_fail.fail_reads(IOCTRL_DEBUG_RESET, NvStatus(0x25));
        init_ioctrl_and_links_masked(&mut dbg_fail, 0x03, |_| {});
        assert!(dbg_fail.writes_to(IOCTRL_DEBUG_RESET).is_empty());
        assert!(dbg_fail.writes_to(IOCTRL_RESET).is_empty());

        // 2. Failed IOCTRL_DEBUG_RESET read on the per-link re-assert step must abort without
        //    writing 0xffff_ffff to IOCTRL_DEBUG_RESET or touching IOCTRL_RESET.
        let mut dbg_pulse_fail = MockBar0::new();
        dbg_pulse_fail.push_reads(IOCTRL_DEBUG_RESET, &[0x0, 0x8000_0003, u32::MAX]);
        init_ioctrl_and_links_masked(&mut dbg_pulse_fail, 0x03, |_| {});
        assert!(
            dbg_pulse_fail
                .writes_to(IOCTRL_DEBUG_RESET)
                .into_iter()
                .all(|v| (v & 0x3c) == 0),
            "unselected debug-reset links must never be released"
        );
        assert!(dbg_pulse_fail.writes_to(IOCTRL_RESET).is_empty());

        // 3. Failed IOCTRL_RESET read must abort BEFORE writing IOCTRL_RESET and exclude all
        //    links from `dlcmd_ok_mask` even if MINION booted.
        let mut rst_fail = MinionBar0::new(0x03);
        rst_fail.0.fail_reads(IOCTRL_RESET, NvStatus(0x25));
        let rep = boot_minion_and_init_links(&mut rst_fail, &hdr, &ucode, |_| {});
        assert!(rep.minion_booted);
        assert_eq!(rep.discovered_mask, Some(0x03));
        assert_eq!(rep.dlcmd_ok_mask, 0);
        assert!(rst_fail.0.writes_to(IOCTRL_RESET).is_empty());

        // 3b. Dropped initial IOCTRL_DEBUG_RESET release (missing common enable 0x8000_0000 or
        //     selected link bit before pulse) must fail closed before writing IOCTRL_RESET.
        let mut dbg_stuck = MinionBar0::new(0x03);
        dbg_stuck
            .0
            .set(IOCTRL_DEBUG_RESET, 0x0000_0003)
            .set_read_only(IOCTRL_DEBUG_RESET);
        let rep_stuck = boot_minion_and_init_links(&mut dbg_stuck, &hdr, &ucode, |_| {});
        assert!(rep_stuck.minion_booted);
        assert_eq!(rep_stuck.discovered_mask, Some(0x03));
        assert_eq!(rep_stuck.dlcmd_ok_mask, 0);
        assert!(dbg_stuck.0.writes_to(IOCTRL_RESET).is_empty());

        // 4. Successful reads preserve normal RMW targeting only selected links (0x03).
        let mut ok_bar = MockBar0::new();
        ok_bar
            .set(IOCTRL_DEBUG_RESET, 0x0000_0100)
            .set(IOCTRL_RESET, 0x0001_0000);
        init_ioctrl_and_links_masked(&mut ok_bar, 0x03, |_| {});
        assert_eq!(ok_bar.get(IOCTRL_DEBUG_RESET), 0x8000_0103);
        assert_eq!(ok_bar.get(IOCTRL_RESET), 0x0001_0300);
    }

    #[test]
    fn clear_hshub_peer_aborts_without_writing_fault_words_on_unreadable_regs() {
        // Faulted HSHUB_CONFIG0 read must NOT write `0xffff_ffff` to HSHUB_CONFIG0 or touch
        // FBHUB/HSHUB_NUM_ACTIVE_LTCS for unrelated NVLink peers.
        let mut bad_c0 = MockBar0::new();
        bad_c0
            .set(HSHUB_CONFIG0, u32::MAX)
            .set(HSHUB_CONFIG1, 0x0000_0301)
            .set(FBHUB_NUM_ACTIVE_LTCS, 0x0003_0000)
            .set(HSHUB_NUM_ACTIVE_LTCS, 0x0003_0000);
        clear_hshub_peer(&mut bad_c0, 0);
        assert!(bad_c0.writes.is_empty());

        // Faulted FBHUB_NUM_ACTIVE_LTCS read also aborts before writing any register.
        let mut bad_fb = MockBar0::new();
        bad_fb
            .set(HSHUB_CONFIG0, 0xfffc_0000)
            .set(HSHUB_CONFIG1, 0x0000_0301)
            .set(FBHUB_NUM_ACTIVE_LTCS, 0xbadf_0001);
        clear_hshub_peer(&mut bad_fb, 0);
        assert!(bad_fb.writes.is_empty());

        // When all reads succeed, direct clear updates only target peer 0 while preserving peer 1.
        let mut ok = MockBar0::new();
        ok.set(HSHUB_CONFIG0, 0xfffc_0000)
            .set(HSHUB_CONFIG1, 0x0000_0301)
            .set(FBHUB_NUM_ACTIVE_LTCS, 0x0003_0000)
            .set(HSHUB_NUM_ACTIVE_LTCS, 0x0003_0000);
        clear_hshub_peer(&mut ok, 0);
        assert_eq!(ok.get(HSHUB_CONFIG0), 0xfffd_0000);
        assert_eq!(ok.get(HSHUB_CONFIG1), 0x0000_0300);
        assert_eq!(ok.get(FBHUB_NUM_ACTIVE_LTCS), 0x0002_0000);
        assert_eq!(ok.get(HSHUB_NUM_ACTIVE_LTCS), 0x0002_0000);
    }
}
