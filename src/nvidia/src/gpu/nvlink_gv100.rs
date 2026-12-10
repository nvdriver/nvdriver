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

use super::gr_golden::is_pri_error;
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

/// Result of per-GPU MINION boot and link initialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinionBootReport {
    pub minion_booted: bool,
    pub minion_status: u32,
    pub dlcmd_ok_mask: u8,
    pub safe_mask: u8,
    pub diag_cmd0_pll: u32,
    pub diag_cmd0_phy: u32,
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

/// Returns `true` if GV100 NVLink IOCTRL (`0x00a0_0000`) is present and out of reset. A
/// failed read, all ones or any PRI error word (`0xbad0_0000..=0xbadf_ffff`, not only the
/// `0xbadf` prefix) is not an IOCTRL.
pub fn has_nvlink_ioctrl<R: RegisterIo>(regs: &mut R) -> bool {
    let disc0 = rd(regs, IOCTRL_BASE);
    disc0 != 0 && !is_pri_error(disc0)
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
    mut delay_us: D,
) -> bool {
    let iters = timeout_ms.saturating_mul(10).max(1);
    for _ in 0..iters {
        if link_state(regs, link) == target {
            return true;
        }
        delay_us(100);
    }
    link_state(regs, link) == target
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
    let mut ready = false;
    for _ in 0..5000u32 {
        if (rd(regs, reg) & DL_CMD_READY) != 0 {
            ready = true;
            break;
        }
        delay_us(10);
    }
    if !ready {
        return false;
    }
    // Issue command (bit 30 clears any prior fault bit, low byte is opcode).
    wr(regs, reg, (cmd & 0xff) | DL_CMD_FAULT);
    // Poll until READY is set again.
    for _ in 0..10_000u32 {
        let v = rd(regs, reg);
        if (v & DL_CMD_READY) != 0 {
            return (v & DL_CMD_FAULT) == 0;
        }
        delay_us(10);
    }
    false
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

/// Pre-MINION IOCTRL & MIF initialization (`_nv038149rm` + `_nv038156rm`), called by
/// `nvlinkStateLoad_GV100` (`_nv047698rm`) before MINION Falcon boot (`_nv038296rm`).
pub fn init_ioctrl_pre_minion<R: RegisterIo>(regs: &mut R) {
    for link in 0..(GV100_MAX_LINKS as u32) {
        let reg = IOCTRL_LINK_CG_BASE + link * IOCTRL_LINK_CG_STRIDE;
        let cur = rd(regs, reg);
        wr(regs, reg, cur | 0xf);
    }
    let cg = rd(regs, IOCTRL_COMMON_CG);
    wr(regs, IOCTRL_COMMON_CG, cg | 0xf);
    wr(regs, MIF_INIT_REG, 0x3);
}

/// Enables GV100 NVLink PLL reference clocks (`_nv021147rm` / `clkNvlinkInitPll_GV100`):
/// 1. `0x132410 |= 0x1000`
/// 2. `0x022424 = (rd & 0xffff_c3f8) | 0x1c17` (enables all 3 master PLL refclks 0, 2, 4)
/// 3. For links `0..6`: `0x132420 + link*0x10 &= !1`
/// 4. Poll `(rd(0x132424 + link*0x10) & 0x20) == 0` for links `0..6` (up to 30 ms).
pub fn enable_nvlink_refclk<R: RegisterIo, D: FnMut(u32)>(regs: &mut R, mut delay_us: D) {
    let ctrl = rd(regs, PTRIM_SYS_NVLINK_PLL_CTRL);
    wr(regs, PTRIM_SYS_NVLINK_PLL_CTRL, ctrl | 0x0000_1000);

    let refclk = rd(regs, PTOP_NVLINK_REFCLK_CFG);
    wr(
        regs,
        PTOP_NVLINK_REFCLK_CFG,
        (refclk & 0xffff_c3f8) | 0x0000_1c17,
    );

    for link in 0..(GV100_MAX_LINKS as u32) {
        let reg = PTRIM_SYS_NVLINK_LINK_CLK_BASE + link * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE;
        let cur = rd(regs, reg);
        wr(regs, reg, cur & !1u32);
    }

    let mut pending = 0x3fu32;
    for _ in 0..300u32 {
        for link in 0..(GV100_MAX_LINKS as u32) {
            if (pending & (1 << link)) != 0 {
                let sts_reg =
                    PTRIM_SYS_NVLINK_LINK_CLK_BASE + link * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE + 4;
                if (rd(regs, sts_reg) & 0x20) == 0 {
                    pending &= !(1 << link);
                }
            }
        }
        if pending == 0 {
            break;
        }
        delay_us(100);
    }
}

/// Releases GV100 NVLink UPHY clock gates, pulses per-link IOCTRL resets, enables
/// all 6 IOCTRL link resets, and sets `DLPL_LINK_CONFIG` bit 31 (`0x8000_0000`).
/// Matches stock 580.178.04 `_nv038282rm` + `_nv020159rm` + `_nv020782rm` +
/// `_nv021147rm` + `_nv038504rm` + `_nv038431rm` + `_nv038406rm` + `_nv038145rm`.
pub fn init_ioctrl_and_links<R: RegisterIo, D: FnMut(u32)>(regs: &mut R, mut delay_us: D) {
    // 0. IOCTRL / MIF / MINION interrupt & clock-gating init (`_nv038149rm`, `_nv038156rm`, `_nv038282rm`).
    init_ioctrl_pre_minion(regs);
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

    // 2. Clear IOCTRL+0x148 reset-disable bits 16..21 (`_nv038504rm`).
    let dis = rd(regs, IOCTRL_DISABLE_RESET);
    wr(regs, IOCTRL_DISABLE_RESET, dis & 0xffc0_ffff);

    // 3. Ensure common reset (bit 31) is deasserted, then pulse per-link reset
    //    in IOCTRL+0x144 (`_nv038431rm`).
    let dbg_base = rd(regs, IOCTRL_DEBUG_RESET) | IOCTRL_DEBUG_RESET_ALL_LINKS;
    wr(regs, IOCTRL_DEBUG_RESET, dbg_base);
    delay_us(20);
    for link in 0..(GV100_MAX_LINKS as u8) {
        let bit = 1u32 << link;
        let cur = rd(regs, IOCTRL_DEBUG_RESET);
        wr(regs, IOCTRL_DEBUG_RESET, cur & !bit);
        delay_us(20);
        let cur2 = rd(regs, IOCTRL_DEBUG_RESET);
        wr(regs, IOCTRL_DEBUG_RESET, cur2 | bit);
        delay_us(20);
    }

    // 4. Deassert link resets in IOCTRL+0x140 bits 8..13 (`_nv038406rm`) and enable
    //    DLPL+0x18 bit 31 (`_nv038145rm`).
    let rst = rd(regs, IOCTRL_RESET);
    wr(
        regs,
        IOCTRL_RESET,
        (rst & 0xffff_c0ff) | IOCTRL_RESET_ALL_LINKS,
    );
    delay_us(20);
    for link in 0..(GV100_MAX_LINKS as u8) {
        let reg = dlpl_base(link) + DLPL_LINK_CONFIG;
        let cur = rd(regs, reg);
        wr(regs, reg, cur | 0x8000_0000);
    }
}

/// PIO-loads MINION IMEM (non-secure + secure) and DMEM from the unpacked 11-word header
/// (`0x114f3f8`) and ucode image (`0x114f3e0`), starts the Falcon CPU, and polls
/// `MINION_STATUS (0xa06830) & 0xff == 1` (`_nv028393rm`, `_nv038296rm`).
pub fn boot_minion<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    header: &[u8],
    ucode: &[u8],
    mut delay_us: D,
) -> (bool, u32) {
    if !has_nvlink_ioctrl(regs) {
        return (false, 0);
    }

    // Exact `_nv047698rm` order: IOCTRL clock-gating (`_nv038149rm`) and MIF (`_nv038156rm`)
    // before MINION Falcon boot (`_nv038296rm`).
    init_ioctrl_pre_minion(regs);

    let st = rd(regs, MINION_STATUS);
    if (st & 0xff) == MINION_STATUS_BOOT {
        init_ioctrl_and_links(regs, &mut delay_us);
        return (true, st);
    }
    if header.len() < 44 {
        return (false, st);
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
        return (false, st);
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
    for _ in 0..1000u32 {
        last_st = rd(regs, MINION_STATUS);
        if (last_st & 0xff) == MINION_STATUS_BOOT {
            init_ioctrl_and_links(regs, &mut delay_us);
            return (true, last_st);
        }
        delay_us(100);
    }
    (false, last_st)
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
    mut delay_us: D,
) -> bool {
    if usize::from(link) >= GV100_MAX_LINKS {
        return false;
    }
    let reg = dlpl_base(link) + DLPL_RXCAL_STATUS;
    let iters = timeout_ms.saturating_mul(10).max(1);
    for _ in 0..iters {
        if (rd(regs, reg) & 0x4) != 0 {
            return true;
        }
        delay_us(100);
    }
    (rd(regs, reg) & 0x4) != 0
}

/// Boots MINION on a GV100 GPU and enables all 6 DLPL links (`DLPL+0x18 = 0xa000_0000`).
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
    let (booted, minion_status) = boot_minion(regs, header, ucode, &mut delay_us);
    if !booted {
        return MinionBootReport {
            minion_booted: false,
            minion_status,
            dlcmd_ok_mask: 0,
            safe_mask: 0,
            diag_cmd0_pll: 0,
            diag_cmd0_phy: 0,
        };
    }

    let diag_cmd0_pll = rd(regs, MINION_DL_CMD_BASE);
    let mut safe_mask = 0u8;
    for link in 0..(GV100_MAX_LINKS as u8) {
        if link_state(regs, link) == LINK_STATE_SWCFG {
            safe_mask |= 1u8 << link;
        }
    }

    MinionBootReport {
        minion_booted: true,
        minion_status,
        dlcmd_ok_mask: GV100_LINK_MASK,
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
    mut delay_us: D,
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
    for _ in 0..1000u32 {
        if (rd(regs, base + DLPL_TX_AN0_CTRL) & 0x0100_0000) != 0 {
            return true;
        }
        delay_us(10);
    }
    false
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
    let mut done = false;
    for _ in 0..1000u32 {
        if (rd(regs, base + DLPL_RX_AN0_CTRL) & 0x0100_0000) != 0 {
            done = true;
            break;
        }
        delay_us(10);
    }
    if !done {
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
        for _ in 0..1000u32 {
            if (rd(regs, base + DLPL_RX_AN0_CTRL) & 0x0100_0000) != 0 {
                break;
            }
            delay_us(10);
        }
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
    let mut cfg0 = rd(regs, HSHUB_CONFIG0);
    let mut cfg1 = rd(regs, HSHUB_CONFIG1);
    let mut cfg2 = rd(regs, HSHUB_CONFIG2);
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
pub fn set_use_nvlink_peer<R: RegisterIo>(regs: &mut R, peer_id: u8, enable: bool) -> (u32, u32) {
    if peer_id >= 8 {
        return (
            rd(regs, FBHUB_NUM_ACTIVE_LTCS),
            rd(regs, HSHUB_NUM_ACTIVE_LTCS),
        );
    }
    let bit = 1u32 << (16 + u32::from(peer_id));
    let mut fbhub = rd(regs, FBHUB_NUM_ACTIVE_LTCS);
    if enable {
        fbhub |= bit;
    } else {
        fbhub &= !bit;
    }
    wr(regs, FBHUB_NUM_ACTIVE_LTCS, fbhub);
    wr(regs, HSHUB_NUM_ACTIVE_LTCS, fbhub);
    let fbhub2 = rd(regs, FBHUB_NUM_ACTIVE_LTCS2);
    wr(regs, HSHUB_NUM_ACTIVE_LTCS2, fbhub2);
    (
        rd(regs, FBHUB_NUM_ACTIVE_LTCS),
        rd(regs, HSHUB_NUM_ACTIVE_LTCS),
    )
}

/// Clears HSHUB NVLink routing for `peer_id` (`0..7`), restoring PCIe routing for that slot.
pub fn clear_hshub_peer<R: RegisterIo>(regs: &mut R, peer_id: u8) {
    if peer_id >= 8 {
        return;
    }
    let _ = set_use_nvlink_peer(regs, peer_id, false);
    let mut cfg0 = rd(regs, HSHUB_CONFIG0);
    let mut cfg1 = rd(regs, HSHUB_CONFIG1);
    let mut cfg2 = rd(regs, HSHUB_CONFIG2);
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

/// The 8-GPU mesh map (record 13 of [`GV100_CE_AUTOCONFIG`]) with the otherwise unassigned
/// 9th physical copy engine (PCE 8) bonded onto LCE 3, as upstream programmed it before #500
/// for `cudaMemcpyPeerAsync` bandwidth on LCE 3 (#134). Stock 580.178.04 leaves PCE 8
/// unassigned (all five record-13 writes in `b3-bar0.txt`). Nothing in the driver programs
/// this map any more; it stays as the reference for decision D1 of #500 (whether to add an
/// opt-in PCE 8 overlay to record 13) and for [`configure_gv100_ce_pce2lce`].
/// - PCE 0 -> LCE 2, PCE 1 + PCE 8 -> LCE 3, PCE 2 + 3 -> LCE 4, PCE 4 + 5 -> LCE 5,
///   PCE 6 -> LCE 6, PCE 7 -> LCE 7; GRCE 0 shares LCE 4, GRCE 1 shares LCE 5.
pub const GV100_NVLINK_PCE2LCE: [u32; 9] = [2, 3, 4, 4, 5, 5, 6, 7, 3];
pub const GV100_NVLINK_GRCE: [u32; 2] = [CE_GRCE_SHARED | 4, CE_GRCE_SHARED | 5];

/// `NV_FUSE_OPT_NVLINK_DISABLE` (Volta/GV100): bits `[5:0]` disable NVLink links `0..5`.
/// On PCIe-only SKUs (Tesla V100-PCIE, Titan V, Quadro GV100 without bridge), all 6 links
/// are disabled (`val & 0x3f == 0x3f`).
pub const NV_FUSE_OPT_NVLINK_DISABLE: u32 = 0x0002_1400;
pub const GV100_ALL_NVLINKS_MASK: u32 = 0x3f;

/// One read of `NV_FUSE_OPT_NVLINK_DISABLE`. Bring-up ([`gv100_ce_bringup`]) fails the CE
/// step on `Unreadable`; prebond ([`prebond_gv100_ce_pce2lce`]) writes nothing unless the
/// read is `Partial`.
enum NvlinkFuse {
    /// Bits `[5:0]` are all set, and the word is not a PRI error.
    AllDisabled,
    /// The word was read and at least one link is not fused off.
    Partial,
    /// The read failed, or the word is all ones or a `0xbad` PRI error.
    Unreadable,
}

fn read_nvlink_fuse<R: RegisterIo>(regs: &mut R) -> NvlinkFuse {
    match regs.read32(NV_FUSE_OPT_NVLINK_DISABLE) {
        Ok(fuse) if !is_pri_error(fuse) => {
            if (fuse & GV100_ALL_NVLINKS_MASK) == GV100_ALL_NVLINKS_MASK {
                NvlinkFuse::AllDisabled
            } else {
                NvlinkFuse::Partial
            }
        }
        _ => NvlinkFuse::Unreadable,
    }
}

/// The topology key `_nv039739rm` (580.178.04, KernelCE HAL +0x178) builds for one GPU and
/// matches against [`GV100_CE_AUTOCONFIG`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv100CeTopology {
    /// Number of NVLinks to the CPU (popcount of the KernelNvlink sysmem link mask).
    pub sysmem_links: u32,
    /// Largest link count to any one peer GPU.
    pub max_links_per_peer: u32,
    /// Number of peer GPUs with at least one link. Ignored by the matcher for switch keys.
    pub num_peers: u32,
    /// Every peer has the same link count (true with no peers).
    pub symmetric: bool,
    /// Every connected link reaches an NVSwitch (remote type 3).
    pub switch_config: bool,
}

impl Gv100CeTopology {
    /// No NVLink peers, no CPU links: the key of a lone or unbridged GPU (record 0).
    pub const EMPTY: Self = Self {
        sysmem_links: 0,
        max_links_per_peer: 0,
        num_peers: 0,
        symmetric: true,
        switch_config: false,
    };

    /// Builds the key from the link count to every other attached GPU (zero entries, i.e.
    /// GPUs without a link, are skipped) the way `_nv039739rm` does: a peer is counted when it
    /// has links, `symmetric` stays set while every counted peer has the running maximum.
    pub fn from_peer_links(sysmem_links: u32, peer_links: &[u32], switch_config: bool) -> Self {
        let mut key = Self {
            sysmem_links,
            switch_config,
            ..Self::EMPTY
        };
        for &links in peer_links {
            if links == 0 {
                continue;
            }
            key.num_peers = key.num_peers.saturating_add(1);
            key.symmetric &= key.max_links_per_peer == 0 || key.max_links_per_peer == links;
            key.max_links_per_peer = key.max_links_per_peer.max(links);
        }
        key
    }
}

/// One `0xd4`-byte record of the 580.178.04 GV100 CE auto-config table (`.data + 0x10c20`,
/// file offset `0xe8f4e0`). Only the first 9 PCE and 2 GRCE words are used; the rest are 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv100CeAutoConfigRecord {
    pub sysmem_links: u32,
    pub max_links_per_peer: u32,
    /// 255 in the NVSwitch records, where the matcher ignores it.
    pub num_peers: u32,
    pub symmetric: bool,
    pub switch_config: bool,
    /// `PCE2LCE_CONFIG(0..9)` as stored and written: the LCE number, or `0xf` = unassigned.
    pub pce2lce_raw: [u8; 9],
    /// The stored GRCE values; [`Self::grce_words`] gives the register words.
    pub grce_raw: [u8; 2],
    pub expose_ce_mask: u32,
}

/// The register word `_nv039739rm` writes for a stored GRCE value: `0xf` (compared as a whole
/// word) means not shared and becomes 0; anything else becomes shared with LCE `raw & 0xf`.
/// A stored 0 therefore means "shared with LCE 0", not "dedicated".
pub const fn gv100_ce_grce_word(raw: u32) -> u32 {
    if raw == 0xf {
        0
    } else {
        CE_GRCE_SHARED | (raw & 0xf)
    }
}

impl Gv100CeAutoConfigRecord {
    /// The key the record is selected by; also what stock stores in the topology cache.
    pub const fn key(&self) -> Gv100CeTopology {
        Gv100CeTopology {
            sysmem_links: self.sysmem_links,
            max_links_per_peer: self.max_links_per_peer,
            num_peers: self.num_peers,
            symmetric: self.symmetric,
            switch_config: self.switch_config,
        }
    }

    /// `PCE2LCE_CONFIG(0..9)` register words.
    pub fn pce2lce(&self) -> [u32; 9] {
        let mut words = [0u32; 9];
        for (word, &raw) in words.iter_mut().zip(self.pce2lce_raw.iter()) {
            *word = u32::from(raw);
        }
        words
    }

    /// `GRCE_CONFIG(0..2)` register words.
    pub const fn grce_words(&self) -> [u32; 2] {
        [
            gv100_ce_grce_word(self.grce_raw[0] as u32),
            gv100_ce_grce_word(self.grce_raw[1] as u32),
        ]
    }

    /// The matcher rule of `_nv039709rm` (KernelCE HAL +0x198): every key field equal, except
    /// that the peer count is not compared for a switch key.
    pub const fn matches(&self, key: &Gv100CeTopology) -> bool {
        self.sysmem_links == key.sysmem_links
            && self.max_links_per_peer == key.max_links_per_peer
            && self.symmetric == key.symmetric
            && self.switch_config == key.switch_config
            && (self.num_peers == key.num_peers || key.switch_config)
    }
}

const fn ce_rec(
    key: (u32, u32, u32, bool, bool),
    pce2lce_raw: [u8; 9],
    grce_raw: [u8; 2],
    expose_ce_mask: u32,
) -> Gv100CeAutoConfigRecord {
    Gv100CeAutoConfigRecord {
        sysmem_links: key.0,
        max_links_per_peer: key.1,
        num_peers: key.2,
        symmetric: key.3,
        switch_config: key.4,
        pce2lce_raw,
        grce_raw,
        expose_ce_mask,
    }
}

/// All 20 records of the 580.178.04 GV100 CE auto-config table, in table order (the matcher
/// returns the first match). Key = (sysmem links, max links per peer, peers, symmetric,
/// switch). Topologies served, where known: 0 no NVLink peer (PCIe, or SXM2 on an adapter);
/// 1-4 CPU NVLink; 5-8 two GPUs with 2/3/4/6 links; 9-10 three GPUs; 11-12 four GPUs x 2
/// links; 13 the 8-GPU hybrid cube mesh (stock writes it on `geodd03`, PCE 8 unassigned);
/// 14-19 NVSwitch. Checked byte for byte by `tools/check_ce_autoconfig_binary.py`.
#[rustfmt::skip]
pub const GV100_CE_AUTOCONFIG: [Gv100CeAutoConfigRecord; 20] = [
    ce_rec((0, 0, 0, true, false), [0xf, 2, 3, 0, 1, 0xf, 0xf, 0xf, 0xf], [0xf, 0xf], 0x0f),
    ce_rec((2, 2, 2, true, false), [0xf, 2, 2, 3, 3, 4, 4, 5, 5], [2, 3], 0x3f),
    ce_rec((3, 3, 1, true, false), [0xf, 2, 2, 3, 3, 4, 4, 5, 5], [2, 3], 0x3f),
    ce_rec((3, 0, 0, true, false), [0xf, 1, 1, 2, 2, 3, 3, 0xf, 0xf], [1, 0xf], 0x0f),
    ce_rec((2, 0, 0, true, false), [0xf, 1, 1, 2, 2, 3, 3, 0xf, 0xf], [1, 0xf], 0x0f),
    ce_rec((0, 2, 1, true, false), [2, 3, 4, 4, 0, 1, 0xf, 0xf, 0xf], [0xf, 0xf], 0x1f),
    ce_rec((0, 3, 1, true, false), [2, 3, 4, 4, 4, 5, 5, 0, 1], [0xf, 0xf], 0x3f),
    ce_rec((0, 4, 1, true, false), [2, 2, 3, 4, 4, 4, 4, 5, 5], [2, 3], 0x3f),
    ce_rec((0, 6, 1, true, false), [2, 3, 4, 4, 4, 4, 4, 5, 5], [5, 3], 0x3f),
    ce_rec((0, 3, 2, true, false), [2, 3, 4, 5, 0, 4, 5, 0, 0xf], [0xf, 0], 0x3f),
    ce_rec((0, 4, 2, false, false), [2, 3, 4, 4, 4, 4, 5, 5, 0], [0xf, 0], 0x3f),
    ce_rec((0, 2, 3, true, false), [2, 3, 4, 4, 5, 5, 6, 6, 0], [0xf, 0], 0x7f),
    ce_rec((0, 2, 3, false, false), [2, 3, 4, 4, 5, 5, 6, 6, 0], [0xf, 0], 0x7f),
    ce_rec((0, 2, 4, false, false), [2, 3, 4, 4, 5, 5, 6, 7, 0xf], [4, 5], 0xff),
    ce_rec((0, 1, 255, true, true), [2, 3, 4, 0, 1, 0xf, 0xf, 0xf, 0xf], [0xf, 0xf], 0x1f),
    ce_rec((0, 2, 255, true, true), [2, 3, 4, 4, 0, 1, 0xf, 0xf, 0xf], [0xf, 0xf], 0x1f),
    ce_rec((0, 3, 255, true, true), [2, 3, 4, 4, 4, 5, 5, 0, 1], [0xf, 0xf], 0x3f),
    ce_rec((0, 4, 255, true, true), [2, 3, 4, 4, 4, 4, 5, 5, 0], [0xf, 0], 0x3f),
    ce_rec((0, 5, 255, true, true), [2, 3, 4, 4, 4, 4, 4, 5, 5], [5, 3], 0x3f),
    ce_rec((0, 6, 255, true, true), [2, 3, 4, 4, 4, 4, 4, 5, 5], [5, 3], 0x3f),
];

/// Index of the first [`GV100_CE_AUTOCONFIG`] record matching `key` (`_nv039709rm`).
pub fn gv100_ce_autoconfig_match(key: &Gv100CeTopology) -> Option<usize> {
    GV100_CE_AUTOCONFIG
        .iter()
        .position(|record| record.matches(key))
}

/// The record `_nv039739rm` programs, given the key cached for this GPU's PCI address (if
/// any) and the current topology key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Only [`gv100_ce_autoconfig_select`] constructs it, so `index` is always in range.
pub struct Gv100CeAutoConfigChoice {
    index: usize,
    matched: bool,
    expose_changed: bool,
}

impl Gv100CeAutoConfigChoice {
    /// Index into [`GV100_CE_AUTOCONFIG`].
    pub const fn index(&self) -> usize {
        self.index
    }

    /// `false` when neither key matched a record; stock then uses record 0 and still
    /// returns success.
    pub const fn matched(&self) -> bool {
        self.matched
    }

    /// Stock calls KernelCE HAL +0x190 (`_nv039701rm`, clears a per-sibling KernelCE field
    /// of unresolved meaning; no register effect): both keys matched, the current record was
    /// chosen, and its expose mask differs from the cached record's.
    pub const fn expose_changed(&self) -> bool {
        self.expose_changed
    }

    pub fn record(&self) -> &'static Gv100CeAutoConfigRecord {
        &GV100_CE_AUTOCONFIG[self.index]
    }

    /// The key stock stores in the topology cache afterwards: the selected record's key, so
    /// record 0's key after a no-match.
    pub fn cache_key(&self) -> Gv100CeTopology {
        self.record().key()
    }
}

/// The cache combiner `_nv039743rm` (KernelCE HAL +0x180) plus `_nv039739rm`'s fallback.
/// The cache is sticky: when both keys match and the cached record exposes an LCE the
/// current one would drop (`cached_expose & !current_expose != 0`), the cached record stays.
/// Otherwise the current record wins; with only one key matching that one is used; with
/// neither, record 0.
pub fn gv100_ce_autoconfig_select(
    cached: Option<&Gv100CeTopology>,
    current: &Gv100CeTopology,
) -> Gv100CeAutoConfigChoice {
    let cached = cached.and_then(gv100_ce_autoconfig_match);
    let current = gv100_ce_autoconfig_match(current);
    let (index, expose_changed) = match (cached, current) {
        (Some(a), Some(b)) => {
            let expose_a = GV100_CE_AUTOCONFIG[a].expose_ce_mask;
            let expose_b = GV100_CE_AUTOCONFIG[b].expose_ce_mask;
            if expose_a & !expose_b != 0 {
                (Some(a), false)
            } else {
                (Some(b), expose_a != expose_b)
            }
        }
        (Some(a), None) => (Some(a), false),
        (None, b) => (b, false),
    };
    Gv100CeAutoConfigChoice {
        index: index.unwrap_or(0),
        matched: index.is_some(),
        expose_changed,
    }
}

/// Writes the CE prod words (`0x104204 = 0x40`, `0x104200 = 0xc242`, `0x104414 + pce * 0x80
/// = 0xa`). It does not touch the map.
fn write_gv100_ce_prod<R: RegisterIo>(regs: &mut R) {
    wr(regs, CE_PCE_OPT, 0x0000_0040);
    wr(regs, CE_LCE_OPT, 0x0000_c242);
    for pce in 0u32..9u32 {
        wr(
            regs,
            CE_PCE_PIPELINED_BASE + pce * CE_PCE_PIPELINED_STRIDE,
            0x0000_000a,
        );
    }
}

/// The writer's map order (`_nv019073rm`, [T] `b3-bar0.txt`): `GRCE_CONFIG(0..2) = 0`, then
/// `PCE2LCE_CONFIG(0..9)`, then the record's GRCE words.
/// Every word is written even after a failed one; returns whether all writes succeeded.
fn write_gv100_ce_map<R: RegisterIo>(regs: &mut R, record: &Gv100CeAutoConfigRecord) -> bool {
    let words = record.map_words();
    let mut ok = regs.write32(CE_GRCE_CONFIG_0, 0).is_ok();
    ok &= regs.write32(CE_GRCE_CONFIG_1, 0).is_ok();
    for (pce, &word) in words[..9].iter().enumerate() {
        ok &= regs
            .write32(CE_PCE2LCE_CONFIG_BASE + (pce as u32) * 4, word)
            .is_ok();
    }
    ok &= regs.write32(CE_GRCE_CONFIG_0, words[9]).is_ok();
    ok &= regs.write32(CE_GRCE_CONFIG_1, words[10]).is_ok();
    ok
}

/// Writes `record`'s map and requires it to read back, with one rewrite allowed. A map that
/// does not read back (twice) may be a mix of the old map and `record` that no record
/// describes.
fn write_and_verify_gv100_ce_map<R: RegisterIo>(
    regs: &mut R,
    record: &Gv100CeAutoConfigRecord,
) -> bool {
    let attempt =
        |regs: &mut R| write_gv100_ce_map(regs, record) && gv100_ce_map_matches(regs, record);
    attempt(regs) || attempt(regs)
}

/// `NV_PMC_ENABLE` and its GV100 copy-engine bits (CE0..CE8). Bring-up holds all of them
/// while it writes a changed map, before any channel exists.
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

/// Number of words [`read_gv100_ce_map`] returns.
pub const GV100_CE_MAP_WORDS: usize = 11;
/// The bits of `GRCE_CONFIG` the map owns: the shared flag and the LCE nibble.
const CE_GRCE_COMPARE_MASK: u32 = CE_GRCE_SHARED | 0xf;

/// Reads `PCE2LCE_CONFIG(0..9)` then `GRCE_CONFIG(0..2)` (the `kernel_ce::REGISTERS` order).
/// `None` when any read fails or returns all ones or a `0xbad` PRI error word.
pub fn read_gv100_ce_map<R: RegisterIo>(regs: &mut R) -> Option<[u32; GV100_CE_MAP_WORDS]> {
    let mut words = [0u32; GV100_CE_MAP_WORDS];
    for (i, word) in words.iter_mut().enumerate() {
        let offset = if i < 9 {
            CE_PCE2LCE_CONFIG_BASE + (i as u32) * 4
        } else {
            CE_GRCE_CONFIG_0 + ((i - 9) as u32) * 4
        };
        let value = regs.read32(offset).ok()?;
        if is_pri_error(value) {
            return None;
        }
        *word = value;
    }
    Some(words)
}

impl Gv100CeAutoConfigRecord {
    /// This record's map in [`read_gv100_ce_map`] order.
    pub fn map_words(&self) -> [u32; GV100_CE_MAP_WORDS] {
        let grce = self.grce_words();
        let mut words = [0u32; GV100_CE_MAP_WORDS];
        for (word, &lce) in words.iter_mut().zip(&self.pce2lce_raw) {
            *word = u32::from(lce);
        }
        words[9] = grce[0];
        words[10] = grce[1];
        words
    }

    /// Whether map words in [`read_gv100_ce_map`] order hold this record: the same LCE in
    /// every PCE word and the same shared flag and LCE in both GRCE words.
    pub fn is_programmed_in(&self, words: &[u32; GV100_CE_MAP_WORDS]) -> bool {
        let expected = self.map_words();
        expected[..9]
            .iter()
            .zip(&words[..9])
            .all(|(&e, &w)| e & 0xf == w & 0xf)
            && expected[9..]
                .iter()
                .zip(&words[9..])
                .all(|(&e, &w)| e & CE_GRCE_COMPARE_MASK == w & CE_GRCE_COMPARE_MASK)
    }
}

/// Whether the hardware already holds `record` (all nine PCE2LCE words and both GRCE words).
/// An unreadable map never matches.
pub fn gv100_ce_map_matches<R: RegisterIo>(regs: &mut R, record: &Gv100CeAutoConfigRecord) -> bool {
    read_gv100_ce_map(regs).is_some_and(|words| record.is_programmed_in(&words))
}

/// GV100 `NV_PMC_BOOT_0`.
const PMC_BOOT_0_GV100: u32 = 0x1400_00a1;

/// `NV_PMC_BOOT_0` chip id 0x140 (GV100, any stepping).
pub const fn is_gv100_boot0(boot0: u32) -> bool {
    boot0 != u32::MAX && (boot0 >> 20) & 0x1ff == 0x140
}

/// Before the first engine reset of a bring-up: if CE0..CE8 are still disabled in
/// `NV_PMC_ENABLE` (as stock `nvidia.ko` leaves them on unload) and NVLink is present, writes
/// the bring-up record ([`gv100_ce_bringup_choice`]) so the CEs come out of reset with it.
/// `Ok(true)` when it wrote the map and the map reads back as the record; `Ok(false)` when it
/// did not write. A map that does not read back after one rewrite fails with
/// `NV_ERR_INVALID_STATE`: the start must not go on with a mixed map that a later skipped
/// bring-up would leave in place.
///
/// A PCE that was unassigned (`0xf`) only latches a new LCE while its CE is in reset (#134).
/// After stock the hardware usually already holds the bring-up record (stock leaves record 0
/// on a GPU without NVLink peers), and then nothing is written.
pub fn prebond_gv100_ce_pce2lce<R: RegisterIo>(regs: &mut R) -> Result<bool, nv_rs_abi::NvStatus> {
    if rd(regs, 0) != PMC_BOOT_0_GV100 {
        return Ok(false);
    }
    let pmc = rd(regs, PMC_ENABLE);
    if pmc == u32::MAX || pmc & PMC_ENABLE_ALL_CE != 0 {
        return Ok(false);
    }
    // Only a fuse word that was read and leaves a link enabled lets prebond write. A failed
    // read or a PRI error word (`0xbadf_1100` has bits `[5:0]` clear) is not "links present".
    if !has_nvlink_ioctrl(regs) || !matches!(read_nvlink_fuse(regs), NvlinkFuse::Partial) {
        return Ok(false);
    }
    let record = gv100_ce_bringup_choice().record();
    if gv100_ce_map_matches(regs, record) {
        return Ok(false);
    }
    if write_and_verify_gv100_ce_map(regs, record) {
        Ok(true)
    } else {
        Err(nv_rs_abi::NvStatus(0x40))
    }
}

/// Programs `record`. When the hardware map differs, it first writes the map (in the order
/// of the 580.178.04 writer `_nv019073rm`) with CE0..CE8 held in reset through
/// `NV_PMC_ENABLE`, then releases them and writes the prod and pipelined registers, so those
/// land on running engines. The map itself is only ever written while the CEs are held. Only
/// for bring-up, before any channel exists. Returns whether the map differed.
///
/// A PCE that the previous owner left unassigned (`0xf`) does not pick up a new bonding while
/// its CE is running (#134).
///
/// The map is written only once a read of `NV_PMC_ENABLE` shows every CE bit clear. If that
/// read fails, returns all ones or a PRI error word, or still shows a CE bit, the value read
/// on entry is written back and the call fails without touching the map. The map must then
/// read back as `record` (after one rewrite at most) before the CEs are released; if it does
/// not, the call fails and the CEs stay held in reset (teardown releases them only through
/// [`gv100_ce_teardown_pmc_enable`]). A failed or invalid
/// read after the CEs are released, or one that still shows any CE bit clear, also fails the
/// call. When the map already matches but `NV_PMC_ENABLE` shows a CE bit clear (an earlier
/// attempt wrote the map and then failed this check), the CEs are held, released and verified
/// again. An all-ones or PRI error read of `NV_PMC_ENABLE` on entry fails the call before any
/// write, even when the map already matches.
///
/// After the release the prod words are written and the map is read once more. That check
/// only reads: a map that no longer reads back as `record`, or cannot be read, is not
/// written again while the CEs run (#134). The CEs are put back in reset and the call fails.
pub fn reset_and_configure_gv100_ce_pce2lce<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    record: &Gv100CeAutoConfigRecord,
    mut delay_us: D,
) -> Result<bool, nv_rs_abi::NvStatus> {
    const INVALID_STATE: nv_rs_abi::NvStatus = nv_rs_abi::NvStatus(0x40);
    let pmc = regs.read32(PMC_ENABLE)?;
    if is_pri_error(pmc) {
        // Without NV_PMC_ENABLE the CEs cannot be held in reset, and a PCE written while its
        // CE runs may not latch (#134); nor can an all-ones word show that every CE runs. Fail
        // closed before deciding whether a reset is needed.
        return Err(INVALID_STATE);
    }
    let changed = !gv100_ce_map_matches(regs, record);
    // A CE an earlier attempt left in reset (its release did not read back) is released and
    // verified again even though that attempt already wrote the map.
    if changed || pmc & PMC_ENABLE_ALL_CE != PMC_ENABLE_ALL_CE {
        regs.write32(PMC_ENABLE, pmc & !PMC_ENABLE_ALL_CE)?;
        let held = regs.read32(PMC_ENABLE);
        if !matches!(held, Ok(v) if !is_pri_error(v) && v & PMC_ENABLE_ALL_CE == 0) {
            let _ = regs.write32(PMC_ENABLE, pmc);
            return Err(INVALID_STATE);
        }
        delay_us(20);
        // The CEs come out of reset only onto the record. A map that does not read back may
        // be a mix of the old map and the record, so they stay held: writing the entry
        // enables back would start them on that mix.
        if !write_and_verify_gv100_ce_map(regs, record) {
            return Err(INVALID_STATE);
        }
        regs.write32(PMC_ENABLE, pmc | PMC_ENABLE_ALL_CE)?;
        let released = regs.read32(PMC_ENABLE)?;
        if is_pri_error(released) || released & PMC_ENABLE_ALL_CE != PMC_ENABLE_ALL_CE {
            return Err(INVALID_STATE);
        }
        delay_us(20);
    }
    write_gv100_ce_prod(regs);
    if !gv100_ce_map_matches(regs, record) {
        // Read-only check. The CEs do not keep running on a map that failed it.
        let _ = regs.write32(PMC_ENABLE, pmc & !PMC_ENABLE_ALL_CE);
        return Err(INVALID_STATE);
    }
    Ok(changed)
}

/// What bring-up (#500) did to the CE map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gv100CeBringup {
    /// A valid ID of another chip, or no NVLink: the `nvlink=0` module option, no IOCTRL, or
    /// every link fused off with MINION not booted. Stock has no KernelNvlink then and
    /// writes nothing.
    Skipped,
    /// Every link fused off but MINION reported booted: record 0, as before #500.
    FusedOff { changed: bool },
    /// The auto-config for an empty topology ([`gv100_ce_bringup_choice`], record 0).
    /// `changed` is whether the map differed (the CEs were then held in reset while it was
    /// written).
    AutoConfig {
        choice: Gv100CeAutoConfigChoice,
        changed: bool,
    },
}

/// The record bring-up programs: `_nv039739rm`'s auto-config of a topology with no trained
/// link and no cached key, which is record 0 (no NVLink peer). The driver does not move the
/// map to an NVLink record after training (#735).
pub fn gv100_ce_bringup_choice() -> Gv100CeAutoConfigChoice {
    gv100_ce_autoconfig_select(None, &Gv100CeTopology::EMPTY)
}

/// #500, at bring-up before PFIFO and the CEs come up: programs the bring-up record whenever
/// the auto-config applies (stock has a KernelNvlink object: GV100, NVLink IOCTRL present,
/// NVLink not disabled by the module option, not every link fused off), whether or not
/// MINION booted or any link trained. A lone SXM2 module on a PCIe adapter (MINION boots, no
/// link trains) therefore keeps record 0, the map stock leaves. The map is written with the
/// CEs held in reset when it changes, which is safe because no channel exists yet.
///
/// `nvlink_ready` (MINION booted) is taken as evidence that the IOCTRL is present: the boot
/// found it, so a later IOCTRL read that fails does not turn the auto-config into a skip.
///
/// A `NV_PMC_BOOT_0` that cannot be read (failed read, all ones, PRI error word) is not a
/// valid ID of another chip. With NVLink enabled or MINION booted the step then fails, so
/// the level does not go on with a map nobody checked. With `nvlink=0` and no MINION boot
/// it still skips and writes nothing.
pub fn gv100_ce_bringup<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    nvlink_enabled: bool,
    nvlink_ready: bool,
    delay_us: D,
) -> Result<Gv100CeBringup, nv_rs_abi::NvStatus> {
    let boot0 = match regs.read32(0) {
        Ok(boot0) if !is_pri_error(boot0) => boot0,
        _ if nvlink_enabled || nvlink_ready => return Err(nv_rs_abi::NvStatus(0x40)),
        _ => return Ok(Gv100CeBringup::Skipped),
    };
    if !is_gv100_boot0(boot0) {
        return Ok(Gv100CeBringup::Skipped);
    }
    // No auto-config and no fused-off record-0 path: nothing reads the fuse.
    let autoconfig_possible = nvlink_enabled && (nvlink_ready || has_nvlink_ioctrl(regs));
    if !autoconfig_possible && !nvlink_ready {
        return Ok(Gv100CeBringup::Skipped);
    }
    // One fuse read decides the path. A failed or PRI read is not "all links off": record 0
    // is not programmed, and the CE step fails instead of reporting success.
    match read_nvlink_fuse(regs) {
        NvlinkFuse::Unreadable => Err(nv_rs_abi::NvStatus(0x40)),
        NvlinkFuse::AllDisabled if !nvlink_ready => Ok(Gv100CeBringup::Skipped),
        NvlinkFuse::AllDisabled => {
            let changed =
                reset_and_configure_gv100_ce_pce2lce(regs, &GV100_CE_AUTOCONFIG[0], delay_us)?;
            Ok(Gv100CeBringup::FusedOff { changed })
        }
        NvlinkFuse::Partial if !autoconfig_possible => Ok(Gv100CeBringup::Skipped),
        NvlinkFuse::Partial => {
            let choice = gv100_ce_bringup_choice();
            let changed = reset_and_configure_gv100_ce_pce2lce(regs, choice.record(), delay_us)?;
            Ok(Gv100CeBringup::AutoConfig { choice, changed })
        }
    }
}

/// Programs the CE prod words and the non-stock bonded map [`GV100_NVLINK_PCE2LCE`] /
/// [`GV100_NVLINK_GRCE`] in the `_nv019124rm` + `b3-bar0.txt` order. Not called by the driver
/// since #500 (bring-up and the peer path use [`GV100_CE_AUTOCONFIG`] records); kept with
/// those constants for decision D1.
pub fn configure_gv100_ce_pce2lce<R: RegisterIo>(regs: &mut R) {
    wr(regs, CE_PCE_OPT, 0x0000_0040);
    wr(regs, CE_LCE_OPT, 0x0000_c242);
    for pce in 0u32..9u32 {
        wr(
            regs,
            CE_PCE_PIPELINED_BASE + pce * CE_PCE_PIPELINED_STRIDE,
            0x0000_000a,
        );
    }
    wr(regs, CE_GRCE_CONFIG_0, 0);
    wr(regs, CE_GRCE_CONFIG_1, 0);
    for (pce, &lce) in GV100_NVLINK_PCE2LCE.iter().enumerate() {
        wr(regs, CE_PCE2LCE_CONFIG_BASE + (pce as u32) * 4, lce);
    }
    wr(regs, CE_GRCE_CONFIG_0, GV100_NVLINK_GRCE[0]);
    wr(regs, CE_GRCE_CONFIG_1, GV100_NVLINK_GRCE[1]);
}

/// Restores GV100 `NV_CE_PCE2LCE_CONFIG(0..8)` and `NV_CE_GRCE_CONFIG(0..1)` to 1:1 reset defaults.
pub fn restore_gv100_ce_pce2lce_default<R: RegisterIo>(regs: &mut R) {
    wr(regs, CE_GRCE_CONFIG_0, 0);
    wr(regs, CE_GRCE_CONFIG_1, 0);
    for pce in 0u32..9u32 {
        wr(regs, CE_PCE2LCE_CONFIG_BASE + pce * 4, pce);
    }
}

/// Whether map words in [`read_gv100_ce_map`] order hold the 1:1 map
/// [`restore_gv100_ce_pce2lce_default`] writes: PCE `i` on LCE `i`, no GRCE shared.
fn is_gv100_ce_default_map(words: &[u32; GV100_CE_MAP_WORDS]) -> bool {
    words[..9]
        .iter()
        .zip(0u32..)
        .all(|(&word, pce)| word & 0xf == pce)
        && words[9..]
            .iter()
            .all(|&word| word & CE_GRCE_COMPARE_MASK == 0)
}

/// The `NV_PMC_ENABLE` value teardown writes back, given the value `saved` when the start
/// began. It is `saved`, except on a GV100 whose write would take a CE out of reset onto a
/// map nobody verified: a failed [`reset_and_configure_gv100_ce_pce2lce`] leaves the CEs
/// held on a map that may be a mix. Those CE bits stay clear unless the map reads back as
/// the 1:1 default (teardown writes it after a MINION boot) or as one of the
/// [`GV100_CE_AUTOCONFIG`] records. The next start then finds the CEs disabled, and prebond
/// programs and verifies the map before they run.
///
/// CEs that already run are not affected, and neither is a chip whose `NV_PMC_BOOT_0`
/// reads as a valid ID of another chip. A read that fails here does not prove the opposite:
/// an unreadable `NV_PMC_BOOT_0` (failed read, all ones, PRI error word) is not another
/// chip, and an unreadable `NV_PMC_ENABLE` does not show that no CE is held, so every CE
/// bit of `saved` is then taken as held. The write of `NV_PMC_ENABLE` may still land when
/// the read did not, and it must not release a CE onto the mix.
pub fn gv100_ce_teardown_pmc_enable<R: RegisterIo>(regs: &mut R, saved: u32) -> u32 {
    if saved & PMC_ENABLE_ALL_CE == 0 {
        return saved;
    }
    if matches!(regs.read32(0), Ok(boot0) if !is_pri_error(boot0) && !is_gv100_boot0(boot0)) {
        return saved;
    }
    let held = match regs.read32(PMC_ENABLE) {
        Ok(now) if !is_pri_error(now) => saved & PMC_ENABLE_ALL_CE & !now,
        _ => saved & PMC_ENABLE_ALL_CE,
    };
    if held == 0 {
        return saved;
    }
    let verified = read_gv100_ce_map(regs).is_some_and(|words| {
        is_gv100_ce_default_map(&words)
            || GV100_CE_AUTOCONFIG
                .iter()
                .any(|record| record.is_programmed_in(&words))
    });
    if verified {
        saved
    } else {
        saved & !held
    }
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
    use nv_rs_abi::NvStatus;

    struct MockRegs {
        ioctrl: u32,
        minion_status: u32,
        cpuctl: u32,
        hshub0: u32,
        hshub1: u32,
        hshub2: u32,
        dlpl_state: [u8; 6],
        rx_token: [u64; 6],
        dlcmd_count: u32,
    }

    impl MockRegs {
        fn new() -> Self {
            Self {
                ioctrl: 0x8020_0005,
                minion_status: 0,
                cpuctl: 0,
                hshub0: HSHUB_CONFIG0_ALL_PCIE,
                hshub1: 0,
                hshub2: 0,
                dlpl_state: [0; 6],
                rx_token: [0; 6],
                dlcmd_count: 0,
            }
        }
    }

    impl RegisterIo for MockRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                IOCTRL_BASE => self.ioctrl,
                MINION_STATUS => self.minion_status,
                HSHUB_CONFIG0 => self.hshub0,
                HSHUB_CONFIG1 => self.hshub1,
                HSHUB_CONFIG2 => self.hshub2,
                a if (MINION_DL_CMD_BASE..MINION_DL_CMD_BASE + 24).contains(&a) => DL_CMD_READY,
                a if (DLPL_BASE..DLPL_BASE + 6 * LINK_STRIDE).contains(&a) => {
                    let link = ((a - DLPL_BASE) / LINK_STRIDE) as usize;
                    let off = (a - DLPL_BASE) % LINK_STRIDE;
                    match off {
                        DLPL_LINK_STATE => u32::from(self.dlpl_state[link]),
                        DLPL_TX_AN0_CTRL | DLPL_RX_AN0_CTRL => 0x0100_0008,
                        DLPL_RX_AN0_RDATA0 => self.rx_token[link] as u32,
                        DLPL_RX_AN0_RDATA1 => (self.rx_token[link] >> 32) as u32,
                        _ => 0,
                    }
                }
                _ => 0,
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                a if a == MINION_BASE + FLCN_CPUCTL => {
                    self.cpuctl = value;
                    if value == 0x2 {
                        self.minion_status = MINION_STATUS_BOOT;
                    }
                }
                a if (MINION_DL_CMD_BASE..MINION_DL_CMD_BASE + 24).contains(&a) => {
                    self.dlcmd_count += 1;
                }
                HSHUB_CONFIG0 => self.hshub0 = value,
                HSHUB_CONFIG1 => self.hshub1 = value,
                HSHUB_CONFIG2 => self.hshub2 = value,
                a if (DLPL_BASE..DLPL_BASE + 6 * LINK_STRIDE).contains(&a) => {
                    let link = ((a - DLPL_BASE) / LINK_STRIDE) as usize;
                    let off = (a - DLPL_BASE) % LINK_STRIDE;
                    if off == DLPL_LINK_CHANGE {
                        match value & 0xff {
                            0x14 | 0x24 => self.dlpl_state[link] = LINK_STATE_SWCFG,
                            0x34 => self.dlpl_state[link] = LINK_STATE_ACTIVE,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    /// GV100 CE and PMC registers as the CE map code sees them. Every write is logged with
    /// the `NV_PMC_ENABLE` value at that moment.
    struct CeHw {
        boot0: u32,
        ioctrl: u32,
        fuse: u32,
        pmc: u32,
        map: [u32; GV100_CE_MAP_WORDS],
        log: [(u32, u32, u32); 128],
        n: usize,
    }

    /// `PMC_ENABLE` with every CE running, as after the bring-up engine reset.
    const PMC_RUNNING: u32 = 0x5fec_dff1 | PMC_ENABLE_ALL_CE;

    fn map_of(record: usize) -> [u32; GV100_CE_MAP_WORDS] {
        let rec = &GV100_CE_AUTOCONFIG[record];
        let mut map = [0u32; GV100_CE_MAP_WORDS];
        map[..9].copy_from_slice(&rec.pce2lce());
        map[9..].copy_from_slice(&rec.grce_words());
        map
    }

    fn map_slot(offset: u32) -> Option<usize> {
        if (CE_PCE2LCE_CONFIG_BASE..CE_PCE2LCE_CONFIG_BASE + 36).contains(&offset) {
            Some(((offset - CE_PCE2LCE_CONFIG_BASE) / 4) as usize)
        } else if offset == CE_GRCE_CONFIG_0 || offset == CE_GRCE_CONFIG_1 {
            Some(9 + ((offset - CE_GRCE_CONFIG_0) / 4) as usize)
        } else {
            None
        }
    }

    impl CeHw {
        /// An SXM2 V100 (NVLink present, not fused) holding `map`, CEs running.
        fn sxm2(map: [u32; GV100_CE_MAP_WORDS]) -> Self {
            Self {
                boot0: PMC_BOOT_0_GV100,
                ioctrl: 0x8020_0005,
                fuse: 0,
                pmc: PMC_RUNNING,
                map,
                log: [(0, 0, 0); 128],
                n: 0,
            }
        }

        fn writes(&self) -> &[(u32, u32, u32)] {
            &self.log[..self.n]
        }

        fn map_writes(&self) -> impl Iterator<Item = (u32, u32, u32)> + '_ {
            self.writes()
                .iter()
                .copied()
                .filter(|&(off, _, _)| map_slot(off).is_some())
        }

        fn pmc_writes(&self) -> usize {
            self.writes()
                .iter()
                .filter(|&&(off, _, _)| off == PMC_ENABLE)
                .count()
        }
    }

    impl RegisterIo for CeHw {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                0 => self.boot0,
                IOCTRL_BASE => self.ioctrl,
                NV_FUSE_OPT_NVLINK_DISABLE => self.fuse,
                PMC_ENABLE => self.pmc,
                a => map_slot(a).map_or(0, |i| self.map[i]),
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                PMC_ENABLE => self.pmc = value,
                a => {
                    if let Some(i) = map_slot(a) {
                        self.map[i] = value;
                    }
                }
            }
            self.log[self.n] = (offset, value, self.pmc);
            self.n += 1;
            Ok(())
        }
    }

    #[test]
    fn bringup_on_adapter_card_keeps_record_0_although_minion_booted() {
        // Warm from stock: record 0 in the registers. MINION booted, no link trained.
        let mut hw = CeHw::sxm2(map_of(0));
        let out = gv100_ce_bringup(&mut hw, true, true, |_| {}).unwrap();
        let Gv100CeBringup::AutoConfig { choice, changed } = out else {
            panic!("{out:?}");
        };
        assert_eq!(
            (choice.index(), choice.matched(), changed),
            (0, true, false)
        );
        assert_eq!(hw.map, map_of(0));
        assert_eq!(
            hw.pmc_writes(),
            0,
            "no CE reset when the map is already record 0"
        );
        // Every map write is record 0's own word: the NVLink map is never written.
        for (off, value, _) in hw.map_writes() {
            let slot = map_slot(off).unwrap();
            assert!(
                value == map_of(0)[slot] || (slot >= 9 && value == 0),
                "{off:#x}={value:#x}"
            );
        }

        // Cold, after a previous owner left the 1:1 map: record 0 with the CEs held in reset.
        let mut hw = CeHw::sxm2([0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0]);
        let out = gv100_ce_bringup(&mut hw, true, false, |_| {}).unwrap();
        assert!(matches!(
            out,
            Gv100CeBringup::AutoConfig { changed: true, .. }
        ));
        assert_eq!(hw.map, map_of(0));
        let first_map: [(u32, u32, u32); 13] =
            core::array::from_fn(|i| hw.map_writes().nth(i).unwrap());
        assert!(first_map
            .iter()
            .all(|&(_, _, pmc)| pmc & PMC_ENABLE_ALL_CE == 0));
        assert_eq!(hw.pmc & PMC_ENABLE_ALL_CE, PMC_ENABLE_ALL_CE);
    }

    #[test]
    fn bringup_record_is_record_0() {
        let choice = gv100_ce_bringup_choice();
        assert_eq!((choice.index(), choice.matched()), (0, true));
        assert_eq!(
            choice.record().pce2lce(),
            [0xf, 2, 3, 0, 1, 0xf, 0xf, 0xf, 0xf]
        );
        assert_eq!(choice.record().grce_words(), [0, 0]);
    }

    /// MINION booted, so the IOCTRL is there: an IOCTRL read that fails afterwards does not
    /// make bring-up skip the map, which would leave the CEs on a map nothing checked.
    #[test]
    fn bringup_after_a_minion_boot_does_not_skip_on_a_failed_ioctrl_read() {
        let mut hw = CeHw::sxm2(map_of(13));
        hw.ioctrl = u32::MAX;
        let out = gv100_ce_bringup(&mut hw, true, true, |_| {}).unwrap();
        assert!(
            matches!(out, Gv100CeBringup::AutoConfig { changed: true, .. }),
            "{out:?}"
        );
        assert_eq!(hw.map, map_of(0));
        // Without a MINION boot a missing IOCTRL still means no NVLink: nothing is written.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.ioctrl = u32::MAX;
        let out = gv100_ce_bringup(&mut hw, true, false, |_| {}).unwrap();
        assert_eq!((out, hw.n), (Gv100CeBringup::Skipped, 0));
    }

    #[test]
    fn bringup_fails_when_the_map_does_not_read_back() {
        // Record 13 left by a previous load, record 0 to program, and the PCE 2 write fails
        // every time: the CEs must not come out of reset onto that mix.
        let mut io = faulty(map_of(13), Fault::WriteErr(CE_PCE2LCE_CONFIG_BASE + 8));
        let out = gv100_ce_bringup(&mut io, true, true, |_| {});
        assert!(out.is_err(), "{out:?}");
        assert!(
            !record_0_or_13(&io.hw.map),
            "the mix stays visible to nobody"
        );
        assert_eq!(io.hw.pmc & PMC_ENABLE_ALL_CE, 0, "the CEs stay held");
        // Every map write ran with the CEs held.
        assert!(io
            .hw
            .map_writes()
            .all(|(_, _, p)| p & PMC_ENABLE_ALL_CE == 0));
        // One failed write: the rewrite while still held lands, bring-up goes on.
        let mut io = faulty(map_of(13), Fault::FirstWriteErr(CE_PCE2LCE_CONFIG_BASE + 8));
        let out = gv100_ce_bringup(&mut io, true, true, |_| {});
        assert!(
            matches!(out, Ok(Gv100CeBringup::AutoConfig { changed: true, .. })),
            "{out:?}"
        );
        assert_eq!(io.hw.map, map_of(0));
    }

    fn record_0_or_13(map: &[u32; GV100_CE_MAP_WORDS]) -> bool {
        GV100_CE_AUTOCONFIG[0].is_programmed_in(map)
            || GV100_CE_AUTOCONFIG[13].is_programmed_in(map)
    }

    #[test]
    fn bringup_without_nvlink_writes_nothing() {
        // Every link fused off, MINION not booted.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.fuse = GV100_ALL_NVLINKS_MASK;
        let out = gv100_ce_bringup(&mut hw, true, false, |_| {}).unwrap();
        assert_eq!(out, Gv100CeBringup::Skipped);
        assert_eq!(hw.n, 0);
        // SXM2 with the nvlink=0 module option.
        let mut hw = CeHw::sxm2([0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0]);
        let out = gv100_ce_bringup(&mut hw, false, false, |_| {}).unwrap();
        assert_eq!((out, hw.n), (Gv100CeBringup::Skipped, 0));
        // No IOCTRL, and not a GV100.
        hw.ioctrl = 0xbadf_1000;
        let out = gv100_ce_bringup(&mut hw, true, false, |_| {}).unwrap();
        assert_eq!((out, hw.n), (Gv100CeBringup::Skipped, 0));
        let mut hw = CeHw::sxm2(map_of(0));
        hw.boot0 = 0x1360_00a1;
        let out = gv100_ce_bringup(&mut hw, true, true, |_| {}).unwrap();
        assert_eq!((out, hw.n), (Gv100CeBringup::Skipped, 0));
    }

    #[test]
    fn bringup_with_every_link_fused_off_but_minion_booted_programs_record_0() {
        // This path does write: the prod words for record 0, as before #500.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.fuse = GV100_ALL_NVLINKS_MASK;
        let out = gv100_ce_bringup(&mut hw, true, true, |_| {}).unwrap();
        assert_eq!(out, Gv100CeBringup::FusedOff { changed: false });
        assert_eq!(hw.map, map_of(0));
    }

    #[test]
    fn prebond_writes_the_bringup_record_only_while_ce_are_disabled() {
        // Stock unloaded from an adapter card: CE bits clear, record 0 left behind. The
        // bring-up record is record 0 too, so nothing is written (master wrote the NVLink map).
        let mut hw = CeHw::sxm2(map_of(0));
        hw.pmc = 0x4200_1120;
        assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(false));
        assert_eq!(hw.n, 0);
        // A map an earlier owner left (here record 13) is replaced by record 0 while the CEs
        // are still disabled, and only the map is written.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.pmc = 0x4200_1120;
        assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(true));
        assert_eq!(hw.map, map_of(0));
        assert_eq!((hw.pmc, hw.pmc_writes()), (0x4200_1120, 0));
        assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(false));
        // The level-3 engine reset then starts every CE, and the later bring-up configure
        // needs no CE reset.
        let mut running = CeHw::sxm2(hw.map);
        let mut delays = 0;
        let changed =
            reset_and_configure_gv100_ce_pce2lce(&mut running, &GV100_CE_AUTOCONFIG[0], |_| {
                delays += 1
            })
            .unwrap();
        assert_eq!((changed, delays, running.pmc_writes()), (false, 0, 0));
        // Had a CE stayed disabled, the configure releases and verifies every CE although the
        // map already matches.
        let mut delays = 0;
        let changed =
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[0], |_| delays += 1)
                .unwrap();
        assert_eq!((changed, delays), (false, 2));
        assert_eq!(hw.pmc & PMC_ENABLE_ALL_CE, PMC_ENABLE_ALL_CE);
        // CEs running, V100-PCIE, nvlink IOCTRL missing, not a GV100: never touch the map.
        let mut hw = CeHw::sxm2(map_of(13));
        assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(false));
        assert_eq!(hw.n, 0);
        let setups: [fn(&mut CeHw); 3] = [
            |hw| hw.fuse = GV100_ALL_NVLINKS_MASK,
            |hw| hw.ioctrl = 0xbadf_1000,
            |hw| hw.boot0 = 0x1360_00a1,
        ];
        for setup in setups {
            let mut hw = CeHw::sxm2(map_of(13));
            hw.pmc = 0x4200_1120;
            setup(&mut hw);
            assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(false));
            assert_eq!(hw.n, 0);
        }
    }

    /// A prebond map that does not read back fails the start (a later bring-up that skips,
    /// on a read that went bad, would otherwise leave the mix in place). One failed write is
    /// repaired by the rewrite.
    #[test]
    fn prebond_fails_when_the_map_does_not_read_back() {
        let mut io = faulty(map_of(13), Fault::WriteErr(CE_PCE2LCE_CONFIG_BASE + 8));
        io.hw.pmc = 0x4200_1120;
        assert_eq!(prebond_gv100_ce_pce2lce(&mut io), Err(NvStatus(0x40)));
        assert_eq!(io.hw.pmc_writes(), 0);
        let mut io = WriteLandsButErrs {
            hw: CeHw::sxm2(map_of(13)),
            offset: CE_PCE2LCE_CONFIG_BASE + 8,
        };
        io.hw.pmc = 0x4200_1120;
        assert_eq!(prebond_gv100_ce_pce2lce(&mut io), Err(NvStatus(0x40)));
        let mut io = faulty(map_of(13), Fault::FirstWriteErr(CE_PCE2LCE_CONFIG_BASE + 8));
        io.hw.pmc = 0x4200_1120;
        assert_eq!(prebond_gv100_ce_pce2lce(&mut io), Ok(true));
        assert_eq!(io.hw.map, map_of(0));
    }

    /// Prebond reads the fuse the way bring-up does. A PRI error word such as `0xbadf_1100`
    /// has bits `[5:0]` clear, so a test of those bits alone takes it for "links present"
    /// and writes the map.
    #[test]
    fn prebond_does_not_program_on_an_unreadable_fuse() {
        for fuse in [0xbadf_1100, 0xbad0_0000, u32::MAX] {
            let mut hw = CeHw::sxm2(map_of(13));
            hw.pmc = 0x4200_1120;
            hw.fuse = fuse;
            assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(false), "{fuse:#x}");
            assert_eq!(hw.n, 0, "{fuse:#x} wrote something");
        }
        struct FuseFails(CeHw);
        impl RegisterIo for FuseFails {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_FUSE_OPT_NVLINK_DISABLE {
                    return Err(NvStatus(0x25));
                }
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.write32(offset, value)
            }
        }
        let mut hw = FuseFails(CeHw::sxm2(map_of(13)));
        hw.0.pmc = 0x4200_1120;
        assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(false));
        assert_eq!(hw.0.n, 0);
        // A valid partial mask still programs the bring-up record.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.pmc = 0x4200_1120;
        hw.fuse = 0x30;
        assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(true));
        assert_eq!(hw.map, map_of(0));
    }

    /// A PRI error word read at `IOCTRL_BASE` is not an IOCTRL. `0xbad0_1000` does not have
    /// the `0xbadf` prefix, and without a MINION boot it must not start the auto-config.
    #[test]
    fn a_pri_error_word_is_not_an_nvlink_ioctrl() {
        for word in [0xbad0_1000, 0xbad0_0000, 0xbadf_1000, u32::MAX, 0] {
            let mut hw = CeHw::sxm2(map_of(13));
            hw.ioctrl = word;
            assert!(!has_nvlink_ioctrl(&mut hw), "{word:#x}");
            let out = gv100_ce_bringup(&mut hw, true, false, |_| {}).unwrap();
            assert_eq!((out, hw.n), (Gv100CeBringup::Skipped, 0), "{word:#x}");
            hw.pmc = 0x4200_1120;
            assert_eq!(prebond_gv100_ce_pce2lce(&mut hw), Ok(false), "{word:#x}");
            assert_eq!(hw.n, 0, "{word:#x}");
        }
        // A MINION boot is enough on its own: the same read does not skip the step.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.ioctrl = 0xbad0_1000;
        let out = gv100_ce_bringup(&mut hw, true, true, |_| {}).unwrap();
        assert!(matches!(
            out,
            Gv100CeBringup::AutoConfig { changed: true, .. }
        ));
        assert_eq!(hw.map, map_of(0));
        // A real discovery word is still an IOCTRL.
        let mut hw = CeHw::sxm2(map_of(13));
        assert!(has_nvlink_ioctrl(&mut hw));
    }

    /// A BOOT0 that cannot be read is not "some other chip". With NVLink in play the CE
    /// step fails; it does not skip and let the level go on with an unchecked map.
    #[test]
    fn bringup_fails_on_an_unreadable_boot0_when_nvlink_is_enabled() {
        for boot0 in [u32::MAX, 0xbadf_1100, 0xbad0_0000] {
            for ready in [true, false] {
                let mut hw = CeHw::sxm2(map_of(13));
                hw.boot0 = boot0;
                let out = gv100_ce_bringup(&mut hw, true, ready, |_| {});
                assert_eq!(out, Err(NvStatus(0x40)), "{boot0:#x} ready={ready}");
                assert_eq!(hw.n, 0, "{boot0:#x} wrote something");
            }
            // A MINION boot with nvlink=0 cannot happen, but it is still NVLink evidence.
            let mut hw = CeHw::sxm2(map_of(13));
            hw.boot0 = boot0;
            assert!(gv100_ce_bringup(&mut hw, false, true, |_| {}).is_err());
            assert_eq!(hw.n, 0);
            // nvlink=0: nothing is read into a decision and nothing is written.
            let mut hw = CeHw::sxm2(map_of(13));
            hw.boot0 = boot0;
            let out = gv100_ce_bringup(&mut hw, false, false, |_| {});
            assert_eq!((out, hw.n), (Ok(Gv100CeBringup::Skipped), 0), "{boot0:#x}");
        }
        struct Boot0Fails(CeHw);
        impl RegisterIo for Boot0Fails {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == 0 {
                    return Err(NvStatus(0x25));
                }
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.write32(offset, value)
            }
        }
        let mut hw = Boot0Fails(CeHw::sxm2(map_of(13)));
        assert!(gv100_ce_bringup(&mut hw, true, true, |_| {}).is_err());
        assert_eq!(hw.0.n, 0);
        // A valid ID of another chip (GP100) still skips, NVLink enabled or not.
        for enabled in [true, false] {
            let mut hw = CeHw::sxm2(map_of(13));
            hw.boot0 = 0x1300_00a1;
            let out = gv100_ce_bringup(&mut hw, enabled, false, |_| {});
            assert_eq!((out, hw.n), (Ok(Gv100CeBringup::Skipped), 0));
        }
    }

    /// A fuse that cannot be read is not "every link fused off". Programming record 0
    /// and returning `Ok(FusedOff)` would hide a failing bus behind a success.
    #[test]
    fn bringup_does_not_treat_an_unreadable_fuse_as_fused_off() {
        for fuse in [u32::MAX, 0xbad0_003f] {
            let mut hw = CeHw::sxm2(map_of(13));
            hw.fuse = fuse;
            let writes = hw.n;
            let out = gv100_ce_bringup(&mut hw, true, true, |_| {});
            assert!(out.is_err(), "fuse {fuse:#x} -> {out:?}");
            assert_eq!(hw.map, map_of(13), "fuse {fuse:#x} programmed the map");
            assert_eq!(hw.n, writes, "fuse {fuse:#x} wrote something");
        }
        struct FuseFails(CeHw);
        impl RegisterIo for FuseFails {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_FUSE_OPT_NVLINK_DISABLE {
                    return Err(NvStatus(0x25));
                }
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.write32(offset, value)
            }
        }
        let mut hw = FuseFails(CeHw::sxm2(map_of(13)));
        let out = gv100_ce_bringup(&mut hw, true, true, |_| {});
        assert!(out.is_err(), "{out:?}");
        assert_eq!(hw.0.map, map_of(13));
        assert_eq!(hw.0.map_writes().count(), 0);
        // A real all-disabled mask still takes the fused-off path, and a partial mask
        // still auto-configures.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.fuse = GV100_ALL_NVLINKS_MASK;
        let out = gv100_ce_bringup(&mut hw, true, true, |_| {}).unwrap();
        assert_eq!(out, Gv100CeBringup::FusedOff { changed: false });
        let mut hw = CeHw::sxm2(map_of(0));
        hw.fuse = 1;
        let out = gv100_ce_bringup(&mut hw, true, true, |_| {}).unwrap();
        assert!(matches!(out, Gv100CeBringup::AutoConfig { .. }), "{out:?}");
    }

    #[test]
    fn reset_and_configure_holds_ce_only_when_the_map_changes() {
        let mut hw = CeHw::sxm2(map_of(0));
        let mut delays = 0;
        let changed =
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {
                delays += 1
            })
            .unwrap();
        assert!(changed);
        assert_eq!((hw.map, hw.pmc, delays), (map_of(13), PMC_RUNNING, 2));
        // The full map is written once, with the CEs in reset. The prod sequence after the
        // release finds it in place and does not write it again.
        assert!(hw.map_writes().all(|(_, _, p)| p & PMC_ENABLE_ALL_CE == 0));
        assert_eq!(hw.map_writes().count(), 13);
        // A GRCE difference alone also counts as a change.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.map[10] = 0;
        assert!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {})
                .unwrap()
        );
        // NV_PMC_ENABLE unreadable while the map must change: fail closed, write nothing.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.pmc = u32::MAX;
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[0], |_| {}),
            Err(NvStatus(0x40))
        );
        assert_eq!(hw.n, 0);
        assert!(gv100_ce_bringup(&mut hw, true, true, |_| {}).is_err());
        assert_eq!(hw.n, 0);
        // Already programmed: no CE reset.
        let mut hw = CeHw::sxm2(map_of(0));
        let changed =
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[0], |_| {}).unwrap();
        assert!(!changed);
        assert_eq!(hw.pmc_writes(), 0);
    }

    /// [`CeHw`] whose `NV_PMC_ENABLE` reads return `value` once anything wrote it.
    struct PmcAfterWrite {
        hw: CeHw,
        value: u32,
    }

    impl RegisterIo for PmcAfterWrite {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == PMC_ENABLE && self.hw.pmc_writes() > 0 {
                return Ok(self.value);
            }
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.hw.write32(offset, value)
        }
    }

    #[test]
    fn bringup_map_is_written_only_once_the_ce_reset_reads_back() {
        // The PMC read after the disable write is a PRI error, all ones, or still shows CE
        // bits: the map is not written and NV_PMC_ENABLE is put back.
        for value in [0xbadf_1100, u32::MAX, PMC_RUNNING] {
            let mut io = PmcAfterWrite {
                hw: CeHw::sxm2(map_of(0)),
                value,
            };
            let out =
                reset_and_configure_gv100_ce_pce2lce(&mut io, &GV100_CE_AUTOCONFIG[13], |_| {});
            assert_eq!(out, Err(NvStatus(0x40)), "{value:#x}");
            assert_eq!(io.hw.map_writes().count(), 0, "{value:#x}");
            assert_eq!(io.hw.map, map_of(0));
            assert_eq!(io.hw.pmc, PMC_RUNNING, "{value:#x}: PMC restored");
        }
        // A PRI error word at entry is refused before any write, like all ones.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.pmc = 0xbadf_1100;
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {}),
            Err(NvStatus(0x40))
        );
        assert_eq!(hw.n, 0);
    }

    /// [`CeHw`] whose `NV_PMC_ENABLE` writes never set the bits in `stuck_off` (a CE that does
    /// not leave reset).
    struct CeStaysInReset {
        hw: CeHw,
        stuck_off: u32,
    }

    impl RegisterIo for CeStaysInReset {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            let value = if offset == PMC_ENABLE {
                value & !self.stuck_off
            } else {
                value
            };
            self.hw.write32(offset, value)
        }
    }

    #[test]
    fn bringup_fails_when_a_ce_stays_in_reset_after_the_release() {
        // 0 -> 13 at bring-up: the release write does not take CE2 (bit 21) out of reset. The
        // readback is a valid word, but the bring-up must not report success.
        let mut io = CeStaysInReset {
            hw: CeHw::sxm2(map_of(0)),
            stuck_off: 1 << 21,
        };
        let out = reset_and_configure_gv100_ce_pce2lce(&mut io, &GV100_CE_AUTOCONFIG[13], |_| {});
        assert_eq!(out, Err(NvStatus(0x40)));
        // The next attempt finds the map already written. It must still see CE2 in reset and
        // fail, not skip the check because the map matches.
        let out = reset_and_configure_gv100_ce_pce2lce(&mut io, &GV100_CE_AUTOCONFIG[13], |_| {});
        assert_eq!(out, Err(NvStatus(0x40)));
        // Once the CE leaves reset, a later attempt with the map in place releases and verifies
        // every CE and succeeds; the map did not differ.
        io.stuck_off = 0;
        let out = reset_and_configure_gv100_ce_pce2lce(&mut io, &GV100_CE_AUTOCONFIG[13], |_| {});
        assert_eq!(out, Ok(false));
        assert_eq!(io.hw.pmc & PMC_ENABLE_ALL_CE, PMC_ENABLE_ALL_CE);
        // With every CE running and the map in place nothing is held in reset.
        io.hw.n = 0;
        let out = reset_and_configure_gv100_ce_pce2lce(&mut io, &GV100_CE_AUTOCONFIG[13], |_| {});
        assert_eq!((out, io.hw.pmc_writes()), (Ok(false), 0));
    }

    #[test]
    fn matching_map_with_an_invalid_pmc_enable_read_fails() {
        // The map already holds the record and nothing is forced, but NV_PMC_ENABLE reads all
        // ones: nothing confirms the CEs run, so the call fails before any write.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.pmc = u32::MAX;
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {}),
            Err(NvStatus(0x40))
        );
        assert_eq!(hw.n, 0);
        let mut hw = CeHw::sxm2(map_of(0));
        hw.pmc = u32::MAX;
        assert!(gv100_ce_bringup(&mut hw, true, true, |_| {}).is_err());
        assert_eq!(hw.n, 0);
        // A valid word with every CE running still takes the no-reset path.
        let mut hw = CeHw::sxm2(map_of(13));
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {}),
            Ok(false)
        );
        assert_eq!(hw.pmc_writes(), 0);
    }

    #[test]
    fn bringup_never_rewrites_a_map_that_reads_back() {
        // 0 -> 13: the map is written and read back with the CEs held. Once they run it is not
        // written again (a PCE written while its CE runs may not latch, #134).
        let mut hw = CeHw::sxm2(map_of(0));
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {}),
            Ok(true)
        );
        assert_eq!(hw.map, map_of(13));
        assert_eq!(hw.map_writes().count(), GV100_CE_MAP_WORDS + 2);
        assert!(hw
            .map_writes()
            .all(|(_, _, pmc)| pmc & PMC_ENABLE_ALL_CE == 0));
        // The map already holds the record and every CE runs: no map write at all.
        let mut hw = CeHw::sxm2(map_of(13));
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {}),
            Ok(false)
        );
        assert_eq!(hw.map_writes().count(), 0);
    }

    /// [`CeHw`] where PCE 2 drops its LCE (to `0xf`) when the CEs leave reset, and where CE map
    /// writes made while any CE runs do not latch (#134).
    struct PceDropsOnRelease {
        hw: CeHw,
    }

    impl RegisterIo for PceDropsOnRelease {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if map_slot(offset).is_some() && self.hw.pmc & PMC_ENABLE_ALL_CE != 0 {
                return Ok(());
            }
            let held = self.hw.pmc & PMC_ENABLE_ALL_CE == 0;
            self.hw.write32(offset, value)?;
            if offset == PMC_ENABLE && held && value & PMC_ENABLE_ALL_CE != 0 {
                self.hw.map[2] = 0xf;
            }
            Ok(())
        }
    }

    #[test]
    fn bringup_fails_when_the_map_no_longer_reads_back_after_the_release() {
        // 13 -> 0 at bring-up: the map reads back while the CEs are held, then PCE 2 loses its
        // LCE when they are released. Bring-up must fail, not report record 0.
        let mut io = PceDropsOnRelease {
            hw: CeHw::sxm2(map_of(13)),
        };
        let out = gv100_ce_bringup(&mut io, true, true, |_| {});
        assert!(out.is_err(), "{out:?}");
        assert!(!GV100_CE_AUTOCONFIG[0].is_programmed_in(&io.hw.map));
    }

    /// A map that did not verify is a mix no record describes. The CEs must stay in reset:
    /// writing the entry `NV_PMC_ENABLE` back would start them on that mix.
    #[test]
    fn a_map_that_fails_verification_leaves_the_ce_held() {
        // Record 13 -> 0 with every CE enabled on entry; the PCE 2 write fails both times.
        let mut io = faulty(map_of(13), Fault::WriteErr(CE_PCE2LCE_CONFIG_BASE + 8));
        let out = gv100_ce_bringup(&mut io, true, true, |_| {});
        assert_eq!(out, Err(NvStatus(0x40)));
        assert!(!record_0_or_13(&io.hw.map), "the map is a mix");
        assert_eq!(
            io.hw.pmc & PMC_ENABLE_ALL_CE,
            0,
            "CEs released onto the mix"
        );
        // No write set a CE bit again once the first map word was written.
        let first_map = io
            .hw
            .writes()
            .iter()
            .position(|&(off, _, _)| map_slot(off).is_some())
            .unwrap();
        assert!(io
            .hw
            .writes()
            .iter()
            .skip(first_map)
            .all(|&(off, v, _)| off != PMC_ENABLE || v & PMC_ENABLE_ALL_CE == 0));
        // A write that lands but reports an error is not trusted either.
        let mut io = WriteLandsButErrs {
            hw: CeHw::sxm2(map_of(13)),
            offset: CE_PCE2LCE_CONFIG_BASE + 8,
        };
        assert!(gv100_ce_bringup(&mut io, true, true, |_| {}).is_err());
        assert_eq!(io.hw.pmc & PMC_ENABLE_ALL_CE, 0);
    }

    /// [`CeHw`] that counts CE map writes attempted while any CE runs, and can break the map
    /// once the CEs leave reset.
    struct AfterRelease {
        hw: CeHw,
        /// PCE 2 drops its LCE (to `0xf`) when the CEs are released.
        drop_pce2: bool,
        /// Map reads return a PRI error word while any CE runs.
        unreadable: bool,
        map_writes_while_running: usize,
    }

    impl RegisterIo for AfterRelease {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.unreadable && map_slot(offset).is_some() && self.hw.pmc & PMC_ENABLE_ALL_CE != 0
            {
                return Ok(0xbadf_1100);
            }
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if map_slot(offset).is_some() && self.hw.pmc & PMC_ENABLE_ALL_CE != 0 {
                self.map_writes_while_running += 1;
            }
            let held = self.hw.pmc & PMC_ENABLE_ALL_CE == 0;
            self.hw.write32(offset, value)?;
            if self.drop_pce2 && offset == PMC_ENABLE && held && value & PMC_ENABLE_ALL_CE != 0 {
                self.hw.map[2] = 0xf;
            }
            Ok(())
        }
    }

    /// The check after the release only reads. A map that no longer matches, or cannot be
    /// read, fails the step; it is not written again while the CEs run.
    #[test]
    fn the_check_after_the_release_never_writes_the_map() {
        for (drop_pce2, unreadable) in [(true, false), (false, true)] {
            let mut io = AfterRelease {
                hw: CeHw::sxm2(map_of(13)),
                drop_pce2,
                unreadable,
                map_writes_while_running: 0,
            };
            let out = gv100_ce_bringup(&mut io, true, true, |_| {});
            let case = (drop_pce2, unreadable);
            assert_eq!(out, Err(NvStatus(0x40)), "{case:?}");
            assert_eq!(io.map_writes_while_running, 0, "{case:?}");
            // The prod words are still written after the release.
            assert!(io
                .hw
                .writes()
                .iter()
                .any(|&(off, v, _)| off == CE_LCE_OPT && v == 0xc242));
            // The CEs do not keep running on a map that failed the check.
            assert_eq!(io.hw.pmc & PMC_ENABLE_ALL_CE, 0, "{case:?}");
        }
        // Without a reset bracket (the map matched on entry, every CE running) the check
        // only reads as well, and the CEs keep running.
        let mut io = AfterRelease {
            hw: CeHw::sxm2(map_of(0)),
            drop_pce2: false,
            unreadable: false,
            map_writes_while_running: 0,
        };
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut io, &GV100_CE_AUTOCONFIG[0], |_| {}),
            Ok(false)
        );
        assert_eq!((io.map_writes_while_running, io.hw.pmc), (0, PMC_RUNNING));
    }

    /// Teardown writes the saved `NV_PMC_ENABLE` back. After a failed map write the CEs are
    /// held on a mix; that write must not release them unless the map reads back as the
    /// default or a stock record.
    #[test]
    fn teardown_releases_held_ce_only_onto_a_verified_map() {
        const HELD: u32 = PMC_RUNNING & !PMC_ENABLE_ALL_CE;
        // The mix a failed 13 -> 0 write leaves (PCE 2 kept record 13's LCE).
        let mut mix = map_of(0);
        mix[2] = map_of(13)[2];
        assert!(!record_0_or_13(&mix));
        let mut hw = CeHw::sxm2(mix);
        hw.pmc = HELD;
        assert_eq!(gv100_ce_teardown_pmc_enable(&mut hw, PMC_RUNNING), HELD);
        assert_eq!(hw.n, 0, "the helper only reads");
        // An unreadable map is not verified either.
        struct MapUnreadable(CeHw);
        impl RegisterIo for MapUnreadable {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if map_slot(offset).is_some() {
                    return Ok(0xbadf_1100);
                }
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.write32(offset, value)
            }
        }
        let mut io = MapUnreadable(CeHw::sxm2(map_of(0)));
        io.0.pmc = HELD;
        assert_eq!(gv100_ce_teardown_pmc_enable(&mut io, PMC_RUNNING), HELD);
        // Held on the 1:1 default or on any stock record: released as saved.
        let mut default = [0u32; GV100_CE_MAP_WORDS];
        for (word, pce) in default[..9].iter_mut().zip(0u32..) {
            *word = pce;
        }
        for map in [default, map_of(0), map_of(13), map_of(19)] {
            let mut hw = CeHw::sxm2(map);
            hw.pmc = HELD;
            assert_eq!(
                gv100_ce_teardown_pmc_enable(&mut hw, PMC_RUNNING),
                PMC_RUNNING
            );
        }
        // Only the CE bits that are held are kept back; one that runs is left alone.
        let mut hw = CeHw::sxm2(mix);
        hw.pmc = HELD | (1 << 6);
        assert_eq!(
            gv100_ce_teardown_pmc_enable(&mut hw, PMC_RUNNING),
            HELD | (1 << 6)
        );
        // CEs running on the mix (nothing to release), a saved value without CE bits, or a
        // valid ID of another chip: the saved value, unchanged.
        let mut hw = CeHw::sxm2(mix);
        assert_eq!(
            gv100_ce_teardown_pmc_enable(&mut hw, PMC_RUNNING),
            PMC_RUNNING
        );
        hw.pmc = HELD;
        assert_eq!(gv100_ce_teardown_pmc_enable(&mut hw, HELD), HELD);
        hw.boot0 = 0x1300_00a1;
        assert_eq!(
            gv100_ce_teardown_pmc_enable(&mut hw, PMC_RUNNING),
            PMC_RUNNING
        );
        // An ID or an enable word that cannot be read proves neither: the mix keeps the CE
        // bits back, a verified map does not.
        for (boot0, pmc) in [
            (u32::MAX, HELD),
            (0xbadf_1100, HELD),
            (PMC_BOOT_0_GV100, u32::MAX),
            (PMC_BOOT_0_GV100, 0xbadf_1100),
        ] {
            let mut hw = CeHw::sxm2(mix);
            hw.boot0 = boot0;
            hw.pmc = pmc;
            assert_eq!(gv100_ce_teardown_pmc_enable(&mut hw, PMC_RUNNING), HELD);
            let mut hw = CeHw::sxm2(map_of(0));
            hw.boot0 = boot0;
            hw.pmc = pmc;
            assert_eq!(
                gv100_ce_teardown_pmc_enable(&mut hw, PMC_RUNNING),
                PMC_RUNNING
            );
        }
    }

    /// The failed bring-up and the teardown that follows it, end to end.
    #[test]
    fn a_failed_bringup_is_not_released_by_teardown() {
        let mut io = faulty(map_of(13), Fault::WriteErr(CE_PCE2LCE_CONFIG_BASE + 8));
        assert!(gv100_ce_bringup(&mut io, true, true, |_| {}).is_err());
        // MINION not booted: teardown does not write the default map. The mix stays, and so
        // does the reset.
        let pmc = gv100_ce_teardown_pmc_enable(&mut io, PMC_RUNNING);
        assert_eq!(pmc & PMC_ENABLE_ALL_CE, 0);
        // MINION booted: teardown writes the default map first. With PCE 2 still refusing
        // writes it does not read back, and the CEs stay held.
        restore_gv100_ce_pce2lce_default(&mut io);
        let pmc = gv100_ce_teardown_pmc_enable(&mut io, PMC_RUNNING);
        assert_eq!(pmc & PMC_ENABLE_ALL_CE, 0);
        // Once the default map lands and reads back, the saved enables go back.
        io.armed = false;
        restore_gv100_ce_pce2lce_default(&mut io);
        assert_eq!(
            gv100_ce_teardown_pmc_enable(&mut io, PMC_RUNNING),
            PMC_RUNNING
        );
    }

    /// A failed bring-up followed by a teardown that cannot read `NV_PMC_BOOT_0` or
    /// `NV_PMC_ENABLE` while its write of `NV_PMC_ENABLE` still lands: the CEs are not
    /// released onto the mix.
    #[test]
    fn teardown_that_cannot_read_boot0_or_pmc_enable_keeps_the_ce_held() {
        for (offset, word) in [
            (0, Err(NvStatus(0x40))),
            (0, Ok(u32::MAX)),
            (0, Ok(0xbadf_1100)),
            (PMC_ENABLE, Err(NvStatus(0x40))),
            (PMC_ENABLE, Ok(u32::MAX)),
            (PMC_ENABLE, Ok(0xbadf_1100)),
        ] {
            let mut io = faulty(map_of(13), Fault::WriteErr(CE_PCE2LCE_CONFIG_BASE + 8));
            assert!(gv100_ce_bringup(&mut io, true, true, |_| {}).is_err());
            assert_eq!(io.hw.pmc & PMC_ENABLE_ALL_CE, 0);
            let mut io = ReadFails {
                hw: io.hw,
                offset,
                word,
            };
            let pmc = gv100_ce_teardown_pmc_enable(&mut io, PMC_RUNNING);
            assert_eq!(pmc & PMC_ENABLE_ALL_CE, 0, "{offset:#x} {word:?}");
            // Nothing but the CE bits is kept back.
            assert_eq!(pmc, PMC_RUNNING & !PMC_ENABLE_ALL_CE);
        }
    }

    /// [`CeHw`] whose reads of `offset` return `word`.
    struct ReadFails {
        hw: CeHw,
        offset: u32,
        word: Result<u32, NvStatus>,
    }

    impl RegisterIo for ReadFails {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == self.offset {
                return self.word;
            }
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.hw.write32(offset, value)
        }
    }

    /// [`CeHw`] whose writes of `offset` take effect but return an error.
    struct WriteLandsButErrs {
        hw: CeHw,
        offset: u32,
    }

    impl RegisterIo for WriteLandsButErrs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.hw.write32(offset, value)?;
            if offset == self.offset {
                return Err(NvStatus(0x40));
            }
            Ok(())
        }
    }

    /// [`CeHw`] with one faulty register path, chosen by `fault`, while `armed`.
    struct Faulty {
        hw: CeHw,
        fault: Fault,
        armed: bool,
    }

    #[derive(Clone, Copy)]
    enum Fault {
        /// Writes of this offset return an error and change nothing.
        WriteErr(u32),
        /// Only the first write of this offset returns an error.
        FirstWriteErr(u32),
    }

    impl RegisterIo for Faulty {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.armed {
                match self.fault {
                    Fault::WriteErr(o) if o == offset => return Err(NvStatus(0x40)),
                    Fault::FirstWriteErr(o) if o == offset => {
                        self.armed = false;
                        return Err(NvStatus(0x40));
                    }
                    _ => {}
                }
            }
            self.hw.write32(offset, value)
        }
    }

    fn faulty(map: [u32; GV100_CE_MAP_WORDS], fault: Fault) -> Faulty {
        Faulty {
            hw: CeHw::sxm2(map),
            fault,
            armed: true,
        }
    }

    #[test]
    fn gv100_minion_boot_dlcmd_token_and_hshub_match_stock_v100() {
        let mut regs = MockRegs::new();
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
        assert_eq!(regs.dlcmd_count, 1);

        let tok = make_discovery_token(0x0000_b300, 4);
        assert_eq!(parse_discovery_token(tok), Some((0x0000_b300, 4)));
        regs.rx_token[3] = tok;
        assert_eq!(read_discovery_token(&mut regs, 3, |_| {}), Some(tok));

        // Stock b2:00.0 active NV2: peer 3 uses links 3 & 5 (mask 0x28).
        let (c0, c1, c2) = program_hshub_peer(&mut regs, 3, (1 << 3) | (1 << 5));
        assert_eq!(c0, 0xfff7_0000);
        assert_eq!(c1, 0x2800_0000);
        assert_eq!(c2, 0x0000_0000);

        clear_hshub_peer(&mut regs, 3);
        assert_eq!(regs.hshub0, HSHUB_CONFIG0_ALL_PCIE);
        assert_eq!(regs.hshub1, 0);
    }

    #[test]
    fn gv100_ce_pce2lce_matches_580_sequence() {
        struct LogRegs {
            log: [(u32, u32); 32],
            len: usize,
        }
        impl RegisterIo for LogRegs {
            fn read32(&mut self, _: u32) -> Result<u32, nv_rs_abi::NvStatus> {
                Ok(0)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
                self.log[self.len] = (offset, value);
                self.len += 1;
                Ok(())
            }
        }
        let mut regs = LogRegs {
            log: [(0, 0); 32],
            len: 0,
        };
        configure_gv100_ce_pce2lce(&mut regs);
        assert_eq!(regs.len, 24);
        assert_eq!(regs.log[0], (0x10_4204, 0x40));
        assert_eq!(regs.log[1], (0x10_4200, 0xc242));
        assert_eq!(regs.log[2], (0x10_4414, 0xa));
        assert_eq!(regs.log[10], (0x10_4814, 0xa));
        assert_eq!(
            &regs.log[11..regs.len],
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
    }

    mod ce_autoconfig {
        use super::super::*;
        use crate::rmapi::providers::kernel_ce::CeMapping;

        include!("nvlink_gv100_ce_vectors.rs");

        fn key(k: (u32, u32, bool, bool, u32)) -> Gv100CeTopology {
            Gv100CeTopology {
                sysmem_links: k.0,
                max_links_per_peer: k.1,
                symmetric: k.2,
                switch_config: k.3,
                num_peers: k.4,
            }
        }

        fn select(current: (u32, u32, bool, bool, u32)) -> Gv100CeAutoConfigChoice {
            gv100_ce_autoconfig_select(None, &key(current))
        }

        #[test]
        fn table_matches_original_records() {
            assert_eq!(ORACLE_RECORDS.len(), GV100_CE_AUTOCONFIG.len());
            for (i, (rec, &(sys, max, peers, sym, sw, pce, grce, expose))) in
                GV100_CE_AUTOCONFIG.iter().zip(ORACLE_RECORDS).enumerate()
            {
                let key = (sys, max, peers, sym, sw);
                let ours = (
                    rec.sysmem_links,
                    rec.max_links_per_peer,
                    rec.num_peers,
                    rec.symmetric,
                    rec.switch_config,
                );
                assert_eq!(ours, key, "record {i} key");
                assert_eq!(rec.pce2lce(), pce, "record {i} pce2lce");
                assert_eq!(rec.grce_raw.map(u32::from), grce, "record {i} grce");
                assert_eq!(rec.expose_ce_mask, expose, "record {i} expose");
            }
        }

        #[test]
        fn literal_records_that_upstream_got_wrong() {
            // Record 8 (NV6 pair): GRCE shares LCE 5 and LCE 3.
            let r8 = &GV100_CE_AUTOCONFIG[8];
            assert_eq!(r8.pce2lce(), [2, 3, 4, 4, 4, 4, 4, 5, 5]);
            assert_eq!(r8.grce_words(), [0x4000_0005, 0x4000_0003]);
            // Record 11 (4 GPUs x 2 links, symmetric) is not record 13.
            let r11 = &GV100_CE_AUTOCONFIG[11];
            assert_eq!(r11.pce2lce(), [2, 3, 4, 4, 5, 5, 6, 6, 0]);
            assert_eq!(r11.grce_words(), [0, 0x4000_0000]);
            assert_eq!(r11.expose_ce_mask, 0x7f);
            // Record 13 (8-GPU mesh, as in b3-bar0.txt): PCE 8 stays unassigned.
            let r13 = &GV100_CE_AUTOCONFIG[13];
            assert_eq!(r13.pce2lce(), [2, 3, 4, 4, 5, 5, 6, 7, 0xf]);
            assert_eq!(r13.grce_words(), [0x4000_0004, 0x4000_0005]);
            assert_eq!(r13.expose_ce_mask, 0xff);
        }

        #[test]
        fn expose_mask_equals_register_derived_present_mask() {
            for (i, rec) in GV100_CE_AUTOCONFIG.iter().enumerate() {
                let mapping = CeMapping {
                    pce2lce: rec.pce2lce(),
                    grce: rec.grce_words(),
                };
                assert_eq!(!mapping.stubbed() & 0x1ff, rec.expose_ce_mask, "record {i}");
            }
        }

        #[test]
        fn grce_word_matches_original_conversion() {
            for &(raw, word) in ORACLE_GRCE_WORD {
                assert_eq!(gv100_ce_grce_word(raw), word, "raw {raw:#x}");
            }
            assert_eq!(gv100_ce_grce_word(0xf), 0);
            assert_eq!(gv100_ce_grce_word(0), CE_GRCE_SHARED);
        }

        #[test]
        fn matcher_matches_original_over_key_grid() {
            assert_eq!(ORACLE_MATCH.len(), 1280);
            for &(k, idx, expose) in ORACLE_MATCH {
                let got = gv100_ce_autoconfig_match(&key(k));
                let want = usize::try_from(idx).ok();
                assert_eq!(got, want, "key {k:?}");
                if let Some(i) = got {
                    assert_eq!(GV100_CE_AUTOCONFIG[i].expose_ce_mask, expose);
                }
            }
        }

        #[test]
        fn every_record_selects_itself() {
            for (i, rec) in GV100_CE_AUTOCONFIG.iter().enumerate() {
                assert_eq!(gv100_ce_autoconfig_match(&rec.key()), Some(i));
                if rec.switch_config {
                    for peers in [0, 1, 7, 255] {
                        let k = Gv100CeTopology {
                            num_peers: peers,
                            ..rec.key()
                        };
                        assert_eq!(gv100_ce_autoconfig_match(&k), Some(i), "{k:?}");
                    }
                }
            }
        }

        #[test]
        fn no_match_falls_back_to_record_0() {
            for k in [
                (0, 5, true, false, 1),
                (0, 1, true, false, 1),
                (0, 9, true, false, 1),
                (0, 0, true, true, 0),
                (4, 2, true, false, 1),
            ] {
                let c = select(k);
                assert_eq!((c.index(), c.matched()), (0, false), "{k:?}");
                assert_eq!(c.cache_key(), Gv100CeTopology::EMPTY);
            }
            assert_eq!(select((0, 5, true, true, 3)).index(), 18);
            assert_eq!(select((0, 1, true, true, 9)).index(), 14);
            // The lone GPU is an exact match for record 0, not the fallback.
            let lone = gv100_ce_autoconfig_select(None, &Gv100CeTopology::EMPTY);
            assert_eq!((lone.index(), lone.matched()), (0, true));
        }

        #[test]
        fn symmetric_and_switch_flags_are_part_of_the_key() {
            assert_eq!(select((0, 2, true, false, 3)).index(), 11);
            assert_eq!(select((0, 2, false, false, 3)).index(), 12);
            assert_eq!(select((0, 2, false, false, 4)).index(), 13);
            assert!(!select((0, 2, true, false, 4)).matched());
            assert_eq!(select((0, 4, false, false, 2)).index(), 10);
            assert!(!select((0, 4, true, false, 2)).matched());
            assert_eq!(select((0, 2, true, true, 3)).index(), 15);
            assert_eq!(select((0, 2, true, false, 1)).index(), 5);
        }

        #[test]
        fn cache_is_sticky_superset() {
            let k = |i: usize| GV100_CE_AUTOCONFIG[i].key();
            let pick = |cached: Option<usize>, current: Gv100CeTopology| {
                gv100_ce_autoconfig_select(cached.map(k).as_ref(), &current)
            };
            assert_eq!(pick(Some(13), k(0)).index(), 13);
            let up = pick(Some(0), k(13));
            assert_eq!((up.index(), up.expose_changed()), (13, true));
            assert_eq!(pick(Some(8), k(13)).index(), 13);
            assert_eq!(pick(Some(13), k(8)).index(), 13);
            assert_eq!(pick(Some(11), k(8)).index(), 11);
            let none = key((0, 5, true, false, 1));
            assert_eq!(pick(Some(5), none).index(), 5);
            assert!(pick(Some(5), none).matched());
            let same = pick(Some(8), k(8));
            assert_eq!((same.index(), same.expose_changed()), (8, false));
            assert_eq!(
                pick(None, none),
                Gv100CeAutoConfigChoice {
                    index: 0,
                    matched: false,
                    expose_changed: false,
                }
            );
            // A cached key that matches nothing behaves like no cache.
            assert_eq!(gv100_ce_autoconfig_select(Some(&none), &k(5)).index(), 5);
        }

        #[test]
        fn key_from_peer_links() {
            let t = Gv100CeTopology::from_peer_links;
            assert_eq!(t(0, &[], false), Gv100CeTopology::EMPTY);
            assert_eq!(t(0, &[0], false), Gv100CeTopology::EMPTY);
            assert_eq!(t(0, &[2], false), key((0, 2, true, false, 1)));
            assert_eq!(t(0, &[6], false), key((0, 6, true, false, 1)));
            assert_eq!(t(0, &[2, 2, 2], false), key((0, 2, true, false, 3)));
            // DGX-1V GPU 0: peers with 1, 1, 2, 2 links, four GPUs without a link.
            let mesh = t(0, &[1, 1, 2, 2, 0, 0, 0], false);
            assert_eq!(mesh, key((0, 2, false, false, 4)));
            assert_eq!(gv100_ce_autoconfig_match(&mesh), Some(13));
            // Ascending vs descending link counts both clear `symmetric`.
            assert!(!t(0, &[2, 1], false).symmetric);
            assert!(!t(0, &[1, 2], false).symmetric);
            assert_eq!(t(3, &[], true), key((3, 0, true, true, 0)));
        }

        #[test]
        fn autoconfig_matches_original_end_to_end() {
            for &((sysmem, links, switch, cached), want) in ORACLE_AUTOCONFIG {
                let (status, pce, grce, expose, stored, hal190) = want;
                assert_eq!(status, 0);
                let current = Gv100CeTopology::from_peer_links(sysmem, links, switch);
                let cached = cached.map(key);
                let choice = gv100_ce_autoconfig_select(cached.as_ref(), &current);
                let rec = choice.record();
                let case = (sysmem, links, switch, cached);
                assert_eq!(rec.pce2lce(), pce, "{case:?}");
                assert_eq!(rec.grce_words(), grce, "{case:?}");
                assert_eq!(rec.expose_ce_mask, expose, "{case:?}");
                assert_eq!(choice.cache_key(), key(stored), "{case:?}");
                assert_eq!(u32::from(choice.expose_changed()), hal190, "{case:?}");
            }
            // Every record is reached end to end with an empty cache.
            let mut seen = [false; 20];
            for &((sysmem, links, switch, cached), _) in ORACLE_AUTOCONFIG {
                if cached.is_none() {
                    let k = Gv100CeTopology::from_peer_links(sysmem, links, switch);
                    seen[gv100_ce_autoconfig_select(None, &k).index()] = true;
                }
            }
            assert_eq!(seen, [true; 20]);
        }
    }
}
