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

/// Returns `true` if GV100 NVLink IOCTRL (`0x00a0_0000`) is present and out of reset.
pub fn has_nvlink_ioctrl<R: RegisterIo>(regs: &mut R) -> bool {
    let disc0 = rd(regs, IOCTRL_BASE);
    disc0 != 0 && disc0 != 0xffff_ffff && (disc0 & 0xffff_0000) != 0xbadf_0000
}

/// Whether `link`'s DLPL state reads ACTIVE now. A failed read, all ones or a PRI error word
/// (whose low byte can look like a state) is not active.
pub fn link_is_active<R: RegisterIo>(regs: &mut R, link: u8) -> bool {
    if usize::from(link) >= GV100_MAX_LINKS {
        return false;
    }
    let word = rd(regs, dlpl_base(link) + DLPL_LINK_STATE);
    !is_pri_error(word) && word & 0xff == u32::from(LINK_STATE_ACTIVE)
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

/// Returns `true` when all 6 GV100 NVLink links are fused off (`NV_FUSE_OPT_NVLINK_DISABLE`).
#[inline]
pub fn nvlink_is_fused_off<R: RegisterIo>(regs: &mut R) -> bool {
    let fuse = regs
        .read32(NV_FUSE_OPT_NVLINK_DISABLE)
        .unwrap_or(GV100_ALL_NVLINKS_MASK);
    (fuse & GV100_ALL_NVLINKS_MASK) == GV100_ALL_NVLINKS_MASK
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
/// = 0xa`), then `record`'s map in the order the 580.178.04 writer `_nv019073rm` uses.
pub fn configure_gv100_ce_record<R: RegisterIo>(regs: &mut R, record: &Gv100CeAutoConfigRecord) {
    wr(regs, CE_PCE_OPT, 0x0000_0040);
    wr(regs, CE_LCE_OPT, 0x0000_c242);
    for pce in 0u32..9u32 {
        wr(
            regs,
            CE_PCE_PIPELINED_BASE + pce * CE_PCE_PIPELINED_STRIDE,
            0x0000_000a,
        );
    }
    write_gv100_ce_map(regs, record);
}

/// The writer's map order (`_nv019073rm`, [T] `b3-bar0.txt`): `GRCE_CONFIG(0..2) = 0`, then
/// `PCE2LCE_CONFIG(0..9)`, then the record's GRCE words.
fn write_gv100_ce_map<R: RegisterIo>(regs: &mut R, record: &Gv100CeAutoConfigRecord) {
    wr(regs, CE_GRCE_CONFIG_0, 0);
    wr(regs, CE_GRCE_CONFIG_1, 0);
    for (pce, &lce) in record.pce2lce_raw.iter().enumerate() {
        wr(
            regs,
            CE_PCE2LCE_CONFIG_BASE + (pce as u32) * 4,
            u32::from(lce),
        );
    }
    let grce = record.grce_words();
    wr(regs, CE_GRCE_CONFIG_0, grce[0]);
    wr(regs, CE_GRCE_CONFIG_1, grce[1]);
}

/// `NV_PMC_ENABLE` and its GV100 copy-engine bits (CE0..CE8). Bring-up holds all of them
/// while no channel exists; a live map switch pulses only the PTOP reset bit of each LCE
/// that needs it ([`Gv100CeEngines`]).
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

/// Hides the LCEs in `unconfirmed` from CE map words in [`read_gv100_ce_map`] order: every
/// PCE bonded to one becomes unassigned (`0xf`), and a GRCE loses its shared bit when it is
/// among them or shares one of them (its copies would run on the unconfirmed LCE's PCEs), so
/// a `CeMapping` built from the words treats them as stubbed. Used after
/// [`Gv100CeSwitch::PulseUnverified`]: the registers hold the new map, but an LCE whose reset
/// pulse was not confirmed must not be offered to clients until a later switch confirms it.
pub fn mask_unconfirmed_lces(words: &mut [u32; GV100_CE_MAP_WORDS], unconfirmed: u16) {
    for word in &mut words[..9] {
        if unconfirmed & (1 << (*word & 0xf)) != 0 {
            *word = (*word & !0xf) | 0xf;
        }
    }
    for (i, word) in words[9..].iter_mut().enumerate() {
        let target = 1u16 << (*word & 0xf);
        if unconfirmed & (1 << i) != 0 || (*word & CE_GRCE_SHARED != 0 && unconfirmed & target != 0)
        {
            *word &= !CE_GRCE_SHARED;
        }
    }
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

    /// Whether map words in [`read_gv100_ce_map`] order hold this record.
    pub fn is_programmed_in(&self, words: &[u32; GV100_CE_MAP_WORDS]) -> bool {
        let grce = self.grce_words();
        self.pce2lce_raw
            .iter()
            .zip(&words[..9])
            .all(|(&lce, &word)| word & 0xf == u32::from(lce))
            && words[9] & CE_GRCE_COMPARE_MASK == grce[0]
            && words[10] & CE_GRCE_COMPARE_MASK == grce[1]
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
/// `record` (the bring-up record, [`gv100_ce_bringup_choice`]) so the CEs come out of reset
/// with it. Returns `true` when it wrote the map.
///
/// A PCE that was unassigned (`0xf`) only latches a new LCE while its CE is in reset (#134).
/// After stock the hardware usually already holds the bring-up record (stock leaves record 0
/// on a GPU without NVLink peers), and then nothing is written.
pub fn prebond_gv100_ce_pce2lce<R: RegisterIo>(
    regs: &mut R,
    record: &Gv100CeAutoConfigRecord,
) -> bool {
    if rd(regs, 0) != PMC_BOOT_0_GV100 {
        return false;
    }
    let pmc = rd(regs, PMC_ENABLE);
    if pmc == u32::MAX || pmc & PMC_ENABLE_ALL_CE != 0 {
        return false;
    }
    if !has_nvlink_ioctrl(regs) || nvlink_is_fused_off(regs) {
        return false;
    }
    if gv100_ce_map_matches(regs, record) {
        return false;
    }
    write_gv100_ce_map(regs, record);
    true
}

/// Programs `record` like [`configure_gv100_ce_record`]. When the hardware map differs, it
/// first writes the map with CE0..CE8 held in reset through `NV_PMC_ENABLE`, then releases
/// them and runs the normal sequence (which also writes the prod and pipelined registers, so
/// those land on running engines). Only for bring-up, before any channel exists. Returns
/// whether the map differed.
///
/// A PCE that the previous owner left unassigned (`0xf`) does not pick up a new bonding while
/// its CE is running (#134).
///
/// The map is written only once a read of `NV_PMC_ENABLE` shows every CE bit clear. If that
/// read fails, returns all ones or a PRI error word, or still shows a CE bit, the value read
/// on entry is written back and the call fails without touching the map. A failed or invalid
/// read after the CEs are released also fails the call.
pub fn reset_and_configure_gv100_ce_pce2lce<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    record: &Gv100CeAutoConfigRecord,
    delay_us: D,
) -> Result<bool, nv_rs_abi::NvStatus> {
    reset_and_configure(regs, record, false, delay_us)
}

/// [`reset_and_configure_gv100_ce_pce2lce`]; `force` holds the CEs in reset even when the map
/// already matches (to repeat reset pulses a phase-2 switch could not confirm).
fn reset_and_configure<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    record: &Gv100CeAutoConfigRecord,
    force: bool,
    mut delay_us: D,
) -> Result<bool, nv_rs_abi::NvStatus> {
    const INVALID_STATE: nv_rs_abi::NvStatus = nv_rs_abi::NvStatus(0x40);
    let pmc = regs.read32(PMC_ENABLE)?;
    let changed = !gv100_ce_map_matches(regs, record);
    if changed || force {
        if is_pri_error(pmc) {
            // Without NV_PMC_ENABLE the CEs cannot be held in reset, and a PCE written while
            // its CE runs may not latch (#134): fail closed rather than write the map
            // unbracketed.
            return Err(INVALID_STATE);
        }
        regs.write32(PMC_ENABLE, pmc & !PMC_ENABLE_ALL_CE)?;
        let held = regs.read32(PMC_ENABLE);
        if !matches!(held, Ok(v) if !is_pri_error(v) && v & PMC_ENABLE_ALL_CE == 0) {
            let _ = regs.write32(PMC_ENABLE, pmc);
            return Err(INVALID_STATE);
        }
        delay_us(20);
        write_gv100_ce_map(regs, record);
        regs.write32(PMC_ENABLE, pmc | PMC_ENABLE_ALL_CE)?;
        if is_pri_error(regs.read32(PMC_ENABLE)?) {
            return Err(INVALID_STATE);
        }
        delay_us(20);
    }
    configure_gv100_ce_record(regs, record);
    Ok(changed)
}

/// Per-PCI-address cache of the topology key the CE auto-config last programmed, stock's
/// 32-slot table (`_nv031515rm` / `_nv031451rm`, keyed by GPU+0xd70). It lives for the
/// module's lifetime, so a GPU never moves to a record that hides an LCE it exposed before
/// ([`gv100_ce_autoconfig_select`]). Whether stock clears a slot when the GPU is removed is
/// unresolved; this cache does not.
///
/// Every slot is one atomic word (PCI address in the high half, packed key and a valid bit in
/// the low half), so lookups and stores for different GPUs may run concurrently. Stores for
/// one address must be serialized by the caller: bring-up of a GPU and the NVLink peer path
/// that touches it never overlap (the peer path only touches activated GPUs).
///
/// Beside the stock table it keeps, per address, the LCEs whose reset pulse a phase-2 switch
/// wrote but could not confirm ([`Gv100CeSwitch::PulseUnverified`]), in a table of its own
/// with the same slot rules. They stay recorded, whatever record is selected next, until a
/// later pass pulses them with every flush read confirmed (or bring-up holds every CE in
/// reset); until then they are hidden from the GPU's CE facts. Not part of stock.
pub struct Gv100CeTopologyCache {
    slots: [core::sync::atomic::AtomicU64; Self::SLOTS],
    unconfirmed: [core::sync::atomic::AtomicU64; Self::SLOTS],
}

impl Gv100CeTopologyCache {
    /// Stock's slot count.
    pub const SLOTS: usize = 32;
    const VALID: u32 = 1 << 31;

    pub const fn new() -> Self {
        Self {
            slots: [const { core::sync::atomic::AtomicU64::new(0) }; Self::SLOTS],
            unconfirmed: [const { core::sync::atomic::AtomicU64::new(0) }; Self::SLOTS],
        }
    }

    /// The LCEs of `address` whose reset pulse is still unconfirmed (bit `i` = LCE `i`).
    pub fn unconfirmed_lces(&self, address: u32) -> u16 {
        self.unconfirmed
            .iter()
            .find_map(|slot| {
                let word = slot.load(core::sync::atomic::Ordering::Acquire);
                (word as u32 & Self::VALID != 0 && (word >> 32) as u32 == address)
                    .then_some(word as u16)
            })
            .unwrap_or(0)
    }

    /// Whether [`Self::set_unconfirmed_lces`] can record a set for `address`: it has a slot
    /// already or one is free.
    pub fn can_track_unconfirmed(&self, address: u32) -> bool {
        self.unconfirmed.iter().any(|slot| {
            let word = slot.load(core::sync::atomic::Ordering::Acquire);
            word == 0 || (word as u32 & Self::VALID != 0 && (word >> 32) as u32 == address)
        })
    }

    /// Records `lces` as the unconfirmed set of `address`; an empty set frees its slot.
    /// `false` when a non-empty set finds no slot.
    pub fn set_unconfirmed_lces(&self, address: u32, lces: u16) -> bool {
        use core::sync::atomic::Ordering;
        let word = (u64::from(address) << 32) | u64::from(Self::VALID | u32::from(lces));
        for slot in &self.unconfirmed {
            let old = slot.load(Ordering::Acquire);
            if old as u32 & Self::VALID != 0 && (old >> 32) as u32 == address {
                slot.store(if lces == 0 { 0 } else { word }, Ordering::Release);
                return true;
            }
        }
        lces == 0
            || self.unconfirmed.iter().any(|slot| {
                slot.compare_exchange(0, word, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            })
    }

    /// The key cached for `address`.
    pub fn lookup(&self, address: u32) -> Option<Gv100CeTopology> {
        self.slots.iter().find_map(|slot| {
            let word = slot.load(core::sync::atomic::Ordering::Acquire);
            let low = word as u32;
            (low & Self::VALID != 0 && (word >> 32) as u32 == address)
                .then(|| Gv100CeTopology::from_packed(low))
        })
    }

    /// Caches `key` for `address`, replacing that address's slot or taking a free one.
    /// `false` when the key does not pack (a field above 255; record keys always pack) or
    /// all 32 slots hold other addresses; the GPU then behaves as uncached.
    pub fn store(&self, address: u32, key: &Gv100CeTopology) -> bool {
        use core::sync::atomic::Ordering;
        let Some(packed) = key.packed() else {
            return false;
        };
        let word = (u64::from(address) << 32) | u64::from(packed | Self::VALID);
        for slot in &self.slots {
            let old = slot.load(Ordering::Acquire);
            if old as u32 & Self::VALID != 0 && (old >> 32) as u32 == address {
                slot.store(word, Ordering::Release);
                return true;
            }
        }
        self.slots.iter().any(|slot| {
            slot.compare_exchange(0, word, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        })
    }
}

/// The driver's one topology cache, shared by bring-up, the pre-reset bond and the NVLink peer
/// path of every GPU.
pub static GV100_CE_TOPOLOGY_CACHE: Gv100CeTopologyCache = Gv100CeTopologyCache::new();

/// The cache address of a PCI function: domain `[31:16]`, bus `[15:8]`, device `[7:3]`,
/// function `[2:0]`.
pub const fn gv100_ce_pci_address(domain: u16, bus: u8, dev: u8, func: u8) -> u32 {
    (domain as u32) << 16 | (bus as u32) << 8 | ((dev as u32) & 0x1f) << 3 | (func as u32) & 7
}

impl Default for Gv100CeTopologyCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Gv100CeTopology {
    /// Packs the key into 26 bits: sysmem links `[7:0]`, max links per peer `[15:8]`, peers
    /// `[23:16]`, symmetric bit 24, switch bit 25. `None` when a count exceeds 255.
    pub fn packed(&self) -> Option<u32> {
        let byte = |v: u32| (v <= 0xff).then_some(v);
        Some(
            byte(self.sysmem_links)?
                | byte(self.max_links_per_peer)? << 8
                | byte(self.num_peers)? << 16
                | u32::from(self.symmetric) << 24
                | u32::from(self.switch_config) << 25,
        )
    }

    /// Inverse of [`Self::packed`].
    pub const fn from_packed(word: u32) -> Self {
        Self {
            sysmem_links: word & 0xff,
            max_links_per_peer: (word >> 8) & 0xff,
            num_peers: (word >> 16) & 0xff,
            symmetric: word & (1 << 24) != 0,
            switch_config: word & (1 << 25) != 0,
        }
    }

    /// The key for one GPU from its live NVLink table, as phase 2 of #500 builds it: active
    /// links are grouped by remote GPU, and only remote GPUs for which `is_live` holds count.
    /// A link the table still marks active counts only if `link_up(link)` confirms it is up
    /// now (the driver passes [`link_is_active`]): training skips links it saved as active,
    /// so the table alone can be stale after a link drops.
    /// `sysmem_links` and `switch_config` are 0 because the driver trains neither CPU NVLink
    /// nor NVSwitch links.
    pub fn from_live_links(
        links: &[super::nvlink::NvlinkLiveLinkInfo],
        mut is_live: impl FnMut(u32) -> bool,
        mut link_up: impl FnMut(u8) -> bool,
    ) -> Self {
        let mut ids = [0u32; GV100_MAX_LINKS];
        let mut counts = [0u32; GV100_MAX_LINKS];
        let mut peers = 0usize;
        for (index, link) in links.iter().enumerate() {
            if !link.active
                || link.remote_gpu_id == 0
                || !is_live(link.remote_gpu_id)
                || !link_up(index as u8)
            {
                continue;
            }
            match ids[..peers].iter().position(|&id| id == link.remote_gpu_id) {
                Some(p) => counts[p] += 1,
                None if peers < GV100_MAX_LINKS => {
                    ids[peers] = link.remote_gpu_id;
                    counts[peers] = 1;
                    peers += 1;
                }
                None => {}
            }
        }
        Self::from_peer_links(0, &counts[..peers], false)
    }
}

/// What bring-up (phase 1 of #500) did to the CE map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gv100CeBringup {
    /// Not a GV100, or no NVLink: the `nvlink=0` module option, no IOCTRL, or every link
    /// fused off with MINION not booted. Stock has no KernelNvlink then and writes nothing.
    Skipped,
    /// Every link fused off but MINION reported booted: record 0, as before #500.
    FusedOff { changed: bool },
    /// The auto-config for an empty topology: record 0 unless the cache holds a record that
    /// exposes more. `cached` is the record the cache matched, `changed` whether the map
    /// differed (the CEs were then held in reset while it was written).
    AutoConfig {
        choice: Gv100CeAutoConfigChoice,
        cached: Option<usize>,
        changed: bool,
    },
}

/// Whether stock would have a KernelNvlink object for this GPU and so run the CE auto-config:
/// a GV100 with the NVLink IOCTRL present, NVLink not disabled by the module option, and not
/// every link fused off. MINION boot and link training do not matter.
pub fn gv100_ce_autoconfig_applies<R: RegisterIo>(regs: &mut R, nvlink_enabled: bool) -> bool {
    nvlink_enabled
        && is_gv100_boot0(rd(regs, 0))
        && has_nvlink_ioctrl(regs)
        && !nvlink_is_fused_off(regs)
}

/// The record bring-up programs: the auto-config of an empty topology (no trained link yet)
/// against this GPU's cache entry. Record 0 unless an earlier load cached a bigger record.
pub fn gv100_ce_bringup_choice(
    cache: &Gv100CeTopologyCache,
    address: Option<u32>,
) -> Gv100CeAutoConfigChoice {
    let cached = address.and_then(|a| cache.lookup(a));
    gv100_ce_autoconfig_select(cached.as_ref(), &Gv100CeTopology::EMPTY)
}

/// Phase 1 of #500, at bring-up before PFIFO and the CEs come up: programs the bring-up
/// record whenever the auto-config applies, whether or not MINION booted or any link
/// trained, and caches its key. A lone SXM2 module on a PCIe adapter (MINION boots, no link
/// trains) therefore keeps record 0, the map stock leaves. The map is written with the CEs
/// held in reset when it changes, which is safe because no channel exists yet. The CEs are
/// also held in reset when an earlier phase-2 switch of this GPU left a pulse unconfirmed;
/// that set is cleared once the reset reads back.
pub fn gv100_ce_bringup<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    cache: &Gv100CeTopologyCache,
    address: Option<u32>,
    nvlink_enabled: bool,
    nvlink_ready: bool,
    delay_us: D,
) -> Result<Gv100CeBringup, nv_rs_abi::NvStatus> {
    if !is_gv100_boot0(rd(regs, 0)) {
        return Ok(Gv100CeBringup::Skipped);
    }
    if gv100_ce_autoconfig_applies(regs, nvlink_enabled) {
        let cached = address.and_then(|a| cache.lookup(a));
        let choice = gv100_ce_autoconfig_select(cached.as_ref(), &Gv100CeTopology::EMPTY);
        let unconfirmed = address.map_or(0, |a| cache.unconfirmed_lces(a));
        let changed = reset_and_configure(regs, choice.record(), unconfirmed != 0, delay_us)?;
        if let Some(a) = address {
            cache.set_unconfirmed_lces(a, 0);
            cache.store(a, &choice.cache_key());
        }
        return Ok(Gv100CeBringup::AutoConfig {
            choice,
            cached: cached.as_ref().and_then(gv100_ce_autoconfig_match),
            changed,
        });
    }
    if nvlink_ready && nvlink_is_fused_off(regs) {
        let changed =
            reset_and_configure_gv100_ce_pce2lce(regs, &GV100_CE_AUTOCONFIG[0], delay_us)?;
        return Ok(Gv100CeBringup::FusedOff { changed });
    }
    Ok(Gv100CeBringup::Skipped)
}

/// `NV_PTOP_DEVICE_INFO(0..64)`.
pub const PTOP_DEVICE_INFO: u32 = 0x0002_2700;
/// Copy-engine and graphics engine classes in the PTOP device-type map
/// (`engine_discovery::device_class`).
const PTOP_CLASS_CE: u32 = 0x793c_eb00;
const PTOP_CLASS_GR: u32 = 0xd334_df00;

/// The copy-engine facts a live map switch needs, decoded from `NV_PTOP_DEVICE_INFO`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv100CeEngines {
    /// The `NV_PMC_ENABLE` bit of LCE `i`, when PTOP lists it with a valid reset field.
    pub reset_bits: [Option<u8>; 9],
    /// The GR runlist plus every CE runlist: what stock stops around a map change
    /// (`_nv018856rm`; [T] runlists 0 and 6..12).
    pub runlist_mask: u32,
    /// Whether the table was read to its end without a PRI error and listed GR and all nine
    /// LCEs with a runlist. A live switch refuses an incomplete table: it could not know it
    /// had stopped every runlist that can reach a CE.
    pub complete: bool,
}

impl Gv100CeEngines {
    /// Walks the device-info chains: an engine-type word gives the class, a data word the
    /// instance, an enum word the runlist (valid bit 4, bits `[24:21]`) and reset bit (valid
    /// bit 2, bits `[13:9]`). A chain ends at a word without bit 31; an all-ones or `0xbad`
    /// word ends the table and leaves it incomplete. Reads at most the 64 table words `words`
    /// yields, so the caller can read PTOP word by word without a buffer.
    pub fn from_device_info(words: impl IntoIterator<Item = u32>) -> Self {
        let mut engines = Self {
            reset_bits: [None; 9],
            runlist_mask: 0,
            complete: false,
        };
        // Bits 0..8: LCE `i` listed with a runlist; bit 9: GR listed with a runlist.
        const ALL_SEEN: u16 = 0x3ff;
        let mut seen = 0u16;
        let mut readable = true;
        let (mut class, mut instance, mut enumeration) = (None, None, None);
        for word in words.into_iter().take(64) {
            if is_pri_error(word) {
                readable = false;
                break;
            }
            match word & 3 {
                1 => instance = Some((word >> 26) & 0xf),
                2 => enumeration = Some(word),
                3 => {
                    class = Some(crate::mmu::engine_discovery::device_class(
                        (word >> 2) & 0x1fff_ffff,
                    ))
                }
                _ => continue,
            }
            if word & (1 << 31) != 0 {
                continue;
            }
            if let (Some(class), Some(enumeration)) = (class, enumeration) {
                let runlist = (enumeration & (1 << 4) != 0).then_some((enumeration >> 21) & 0xf);
                let is_ce = class == PTOP_CLASS_CE;
                if is_ce || class == PTOP_CLASS_GR {
                    if let Some(runlist) = runlist {
                        engines.runlist_mask |= 1 << runlist;
                        seen |= match (is_ce, instance) {
                            (false, _) => 1 << 9,
                            (true, Some(lce)) if lce < 9 => 1 << lce,
                            (true, _) => 0,
                        };
                    }
                }
                if let (true, Some(lce)) = (is_ce, instance) {
                    if let Some(slot) = engines.reset_bits.get_mut(lce as usize) {
                        if enumeration & (1 << 2) != 0 {
                            *slot = Some(((enumeration >> 9) & 0x1f) as u8);
                        }
                    }
                }
            }
            (class, instance, enumeration) = (None, None, None);
        }
        engines.complete = readable && seen == ALL_SEEN;
        engines
    }
}

/// GV100 PFIFO registers the live map switch brackets the write with.
pub const PFIFO_SCHED_DISABLE: u32 = 0x0000_2630;
pub const PFIFO_RUNLIST_PREEMPT: u32 = 0x0000_2638;
/// Polls of `PFIFO_RUNLIST_PREEMPT`, 1 us apart, before a runlist counts as stuck (the bound
/// the driver's other runlist preempts use).
pub const CE_SWITCH_PREEMPT_POLLS: u32 = 50_000;

/// Outcome of [`switch_gv100_ce_pce2lce`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gv100CeSwitch {
    /// The hardware already held the record and no earlier pulse was unconfirmed: nothing
    /// paused or written. (Stock rewrites the same words under the full bracket; skipping
    /// avoids preempting a live GPU for nothing.)
    Unchanged,
    /// The map was rewritten and every LCE that still needed a pulse was pulsed and
    /// confirmed. `pulsed` has bit `i` set for every LCE whose engine was pulsed through
    /// `NV_PMC_ENABLE` (the switch's own pulses plus any repeated unconfirmed ones).
    Switched { pulsed: u16 },
    /// The map was rewritten and every pulse written, but some LCE's pulse is still not
    /// confirmed: `unverified` is every such LCE after this call, those a flush read failed
    /// for now and those an earlier call left unconfirmed that this one could not confirm.
    /// Their PCEs may not have latched. Scheduling was restored. The caller must refresh its
    /// CE facts (the registers changed) with the `unverified` LCEs hidden
    /// ([`mask_unconfirmed_lces`]), keep the set for the next call and must not treat the
    /// record as programmed.
    PulseUnverified { pulsed: u16, unverified: u16 },
    /// `runlist` did not finish preempting. Scheduling was restored and the map left as it was.
    /// Stock would go on into recovery; aborting is a deliberate deviation.
    PreemptTimeout { runlist: u32 },
    /// LCE `lce` needs a reset pulse but PTOP gave it no reset bit. Nothing was touched.
    NoResetBit { lce: u32 },
    /// The CE map, `NV_PMC_ENABLE`, `PFIFO_SCHED_DISABLE` or the PTOP table was unreadable
    /// (failed, all ones or a PRI error word, or the table incomplete), or an engine that
    /// needs a pulse was not enabled. Nothing was touched.
    Unreadable,
    /// The map differs but the GPU has no PCI address or no free slot for its unconfirmed
    /// LCEs, so a pulse that fails to flush could not be remembered. Nothing was touched
    /// ([`gv100_ce_peer_update`] only).
    Untracked,
}

/// Calls `pulse(lce)` for every LCE a switch from `old` to `record` must reset, each once:
/// [`for_each_switch_pulse`] in stock's order, then every LCE of `unconfirmed` (an earlier
/// switch's pulse that did not flush) not already listed, lowest first.
fn for_each_pulse(
    old: &[u32; GV100_CE_MAP_WORDS],
    record: &Gv100CeAutoConfigRecord,
    unconfirmed: u16,
    mut pulse: impl FnMut(u32),
) {
    let mut done = 0u16;
    for_each_switch_pulse(old, record, |lce| {
        done |= 1 << lce;
        pulse(lce);
    });
    for lce in 0..16u32 {
        if unconfirmed & !done & (1 << lce) != 0 {
            pulse(lce);
        }
    }
}

/// Calls `pulse(lce)` in stock's order for every LCE the switch from `old` to `record` must
/// reset, each once: for every PCE that was unassigned (`0xf`) and is now assigned, its new
/// LCE, then each GRCE that `record` shares with that LCE. These are the PCEs that only latch
/// while their engine is in reset (#134).
fn for_each_switch_pulse(
    old: &[u32; GV100_CE_MAP_WORDS],
    record: &Gv100CeAutoConfigRecord,
    mut pulse: impl FnMut(u32),
) {
    let grce = record.grce_words();
    let mut done = 0u16;
    for (pce, &new) in record.pce2lce_raw.iter().enumerate() {
        let new = u32::from(new);
        if old[pce] & 0xf != 0xf || new == 0xf {
            continue;
        }
        let sharing = grce
            .iter()
            .enumerate()
            .filter(|&(_, &word)| word & CE_GRCE_SHARED != 0 && word & 0xf == new)
            .map(|(i, _)| i as u32);
        for lce in core::iter::once(new).chain(sharing) {
            if done & (1 << lce) == 0 {
                done |= 1 << lce;
                pulse(lce);
            }
        }
    }
}

/// Phase-2 map switch on a live GPU, in stock's order (`_nv019124rm` -> `_nv018856rm`,
/// `_nv019073rm`, `_nv018862rm`; [T] `b3-bar0.txt`):
///
/// 1. For each runlist in `engines.runlist_mask`, lowest first: set its
///    `PFIFO_SCHED_DISABLE` bit, write its `PFIFO_RUNLIST_PREEMPT` bit, poll until clear. On a
///    timeout, clear the scheduling bits this call set and return without touching the map.
/// 2. `GRCE_CONFIG(0..2) = 0`, `PCE2LCE_CONFIG(0..9)`, the new GRCE words.
/// 3. Pulse (off, flush read, on, flush read of `NV_PMC_ENABLE`) the reset bit of each LCE
///    [`for_each_switch_pulse`] lists, then of each LCE in `unconfirmed` not among them, and
///    nothing else.
/// 4. Clear the scheduling bits this call set.
///
/// Channels are never unbound or torn down: they are preempted and resume on the new PCEs.
/// Stock also resubmits each runlist (empty, then with its current length) before the
/// preempt; the driver does not track a runlist's current length outside the builder, so it
/// only preempts, which never shrinks a live runlist. The caller must hold the lock that
/// serializes runlist submits and preempts for this GPU, and must refresh its cached CE
/// mapping after a switch.
///
/// `unconfirmed` is the set an earlier call left unconfirmed
/// ([`Gv100CeSwitch::PulseUnverified`]), whatever record it targeted: those LCEs are pulsed
/// again even when the hardware already holds `record` or the switch itself would not reset
/// them (their PCE is no longer unassigned in the live map). The result is
/// [`Gv100CeSwitch::Switched`] only when none of them, and none of this call's own pulses, is
/// left unconfirmed.
pub fn switch_gv100_ce_pce2lce<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    record: &Gv100CeAutoConfigRecord,
    unconfirmed: u16,
    engines: &Gv100CeEngines,
    mut delay_us: D,
) -> Gv100CeSwitch {
    let Some(old) = read_gv100_ce_map(regs) else {
        return Gv100CeSwitch::Unreadable;
    };
    if record.is_programmed_in(&old) && unconfirmed == 0 {
        return Gv100CeSwitch::Unchanged;
    }
    if !engines.complete {
        return Gv100CeSwitch::Unreadable;
    }
    let mut missing = None;
    let (mut pulse_mask, mut ours) = (0u32, 0u32);
    for_each_pulse(&old, record, unconfirmed, |lce| {
        match engines.reset_bits.get(lce as usize).copied().flatten() {
            Some(bit) => {
                pulse_mask |= 1 << (bit & 0x1f);
                if unconfirmed & (1 << lce) != 0 {
                    ours |= 1 << (bit & 0x1f);
                }
            }
            None => missing = missing.or(Some(lce)),
        }
    });
    if let Some(lce) = missing {
        return Gv100CeSwitch::NoResetBit { lce };
    }
    // Every engine to pulse must be running (a pulse turns its bit back on), unless it is an
    // unconfirmed LCE of ours: an earlier pulse's "on" write may have been lost with its flush
    // read, and this pulse turns it back on. A bogus NV_PMC_ENABLE or PFIFO_SCHED_DISABLE read
    // (failed, all ones, PRI error) must never be written back, even on a transition that
    // needs no pulse.
    let pmc = rd(regs, PMC_ENABLE);
    let prior = rd(regs, PFIFO_SCHED_DISABLE);
    if is_pri_error(pmc) || pulse_mask & !pmc & !ours != 0 || is_pri_error(prior) {
        return Gv100CeSwitch::Unreadable;
    }
    let mut set_here = 0u32;
    for runlist in 0..32u32 {
        let bit = 1u32 << runlist;
        if engines.runlist_mask & bit == 0 {
            continue;
        }
        set_here |= bit & !prior;
        wr(regs, PFIFO_SCHED_DISABLE, prior | set_here);
        wr(regs, PFIFO_RUNLIST_PREEMPT, bit);
        let mut done = false;
        for _ in 0..CE_SWITCH_PREEMPT_POLLS {
            let pending = rd(regs, PFIFO_RUNLIST_PREEMPT);
            if is_pri_error(pending) {
                break;
            }
            if pending & bit == 0 {
                done = true;
                break;
            }
            delay_us(1);
        }
        if !done {
            resume_runlists(regs, set_here, prior);
            return Gv100CeSwitch::PreemptTimeout { runlist };
        }
    }
    write_gv100_ce_map(regs, record);
    let (mut pulsed, mut unverified) = (0u16, 0u16);
    // Each pulse starts from the NV_PMC_ENABLE value validated before the bracket (plus the
    // engines this bracket turned back on), not a fresh read: nothing else writes it while
    // the caller holds the RM lock, and a failed read must not skip the write that turns the
    // engine back on. A failed write or flush read is recorded instead: the pulse may not
    // have reached the engine, or the engine may still be off.
    let mut on = pmc;
    for_each_pulse(&old, record, unconfirmed, |lce| {
        if let Some(bit) = engines.reset_bits.get(lce as usize).copied().flatten() {
            let mask = 1u32 << (bit & 0x1f);
            let off_ok = regs.write32(PMC_ENABLE, on & !mask).is_ok();
            let off_ok = flush_ok(regs, PMC_ENABLE) && off_ok;
            on |= mask;
            let on_ok = regs.write32(PMC_ENABLE, on).is_ok();
            let on_ok = flush_ok(regs, PMC_ENABLE) && on_ok;
            pulsed |= 1 << lce;
            if !(off_ok && on_ok) {
                unverified |= 1 << lce;
            }
        }
    });
    resume_runlists(regs, set_here, prior);
    if unverified != 0 {
        Gv100CeSwitch::PulseUnverified { pulsed, unverified }
    } else {
        Gv100CeSwitch::Switched { pulsed }
    }
}

/// A flush read that returned a value (not an error, all ones or a `0xbad` PRI word).
fn flush_ok<R: RegisterIo>(regs: &mut R, offset: u32) -> bool {
    regs.read32(offset).is_ok_and(|v| !is_pri_error(v))
}

/// Clears the `PFIFO_SCHED_DISABLE` bits in `mask` (the ones the switch set), keeping any
/// other bit as it is now. If the re-read fails, the bits are cleared from `entry`, the value
/// validated when the bracket began: the caller's lock keeps every other writer out, so that
/// is exactly the state before the switch. The restoring write is never skipped.
fn resume_runlists<R: RegisterIo>(regs: &mut R, mask: u32, entry: u32) {
    if mask == 0 {
        return;
    }
    let sched = match regs.read32(PFIFO_SCHED_DISABLE) {
        Ok(v) if !is_pri_error(v) => v,
        _ => entry,
    };
    wr(regs, PFIFO_SCHED_DISABLE, sched & !mask);
}

/// What phase 2 of #500 decided and did for one GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv100CePeerUpdate {
    /// The record selected for the current key and the cache entry.
    pub choice: Gv100CeAutoConfigChoice,
    /// The record the cache entry matched before this update, if any.
    pub cached: Option<usize>,
    pub switch: Gv100CeSwitch,
    /// The LCEs whose reset pulse is unconfirmed after this update (this one's or an earlier
    /// one's): the GPU's CE facts must hide them ([`mask_unconfirmed_lces`]).
    pub unconfirmed: u16,
}

impl Gv100CePeerUpdate {
    /// Whether the hardware map changed (the caller must then refresh the GPU's CE facts).
    pub const fn changed(&self) -> bool {
        matches!(
            self.switch,
            Gv100CeSwitch::Switched { .. } | Gv100CeSwitch::PulseUnverified { .. }
        )
    }
}

/// Phase 2 of #500, after NVLink training or a peer change: selects the record for `key`
/// against the cache entry of `address` and switches to it with [`switch_gv100_ce_pce2lce`]
/// only if the hardware does not already hold it or an earlier pulse of this GPU is still
/// unconfirmed. The cache entry is updated only when the hardware holds the selected record
/// afterwards with every pulse confirmed, so an aborted or unconfirmed switch is repeated by
/// the next update rather than remembered as done. The unconfirmed set is kept in `cache`
/// per address across updates, whatever record they select; a GPU whose set cannot be kept
/// (no address, no free slot) is never switched ([`Gv100CeSwitch::Untracked`]).
pub fn gv100_ce_peer_update<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    cache: &Gv100CeTopologyCache,
    address: Option<u32>,
    key: &Gv100CeTopology,
    engines: &Gv100CeEngines,
    delay_us: D,
) -> Gv100CePeerUpdate {
    let cached_key = address.and_then(|a| cache.lookup(a));
    let choice = gv100_ce_autoconfig_select(cached_key.as_ref(), key);
    let tracked = address.filter(|&a| cache.can_track_unconfirmed(a));
    let unconfirmed = tracked.map_or(0, |a| cache.unconfirmed_lces(a));
    let switch = match tracked {
        Some(_) => switch_gv100_ce_pce2lce(regs, choice.record(), unconfirmed, engines, delay_us),
        None if gv100_ce_map_matches(regs, choice.record()) => Gv100CeSwitch::Unchanged,
        None => Gv100CeSwitch::Untracked,
    };
    let unconfirmed = match switch {
        Gv100CeSwitch::Unchanged | Gv100CeSwitch::Switched { .. } => 0,
        Gv100CeSwitch::PulseUnverified { unverified, .. } => unverified,
        _ => unconfirmed,
    };
    if let Some(a) = tracked {
        cache.set_unconfirmed_lces(a, unconfirmed);
    }
    if matches!(
        switch,
        Gv100CeSwitch::Unchanged | Gv100CeSwitch::Switched { .. }
    ) {
        if let Some(a) = address {
            cache.store(a, &choice.cache_key());
        }
    }
    Gv100CePeerUpdate {
        choice,
        cached: cached_key.as_ref().and_then(gv100_ce_autoconfig_match),
        switch,
        unconfirmed,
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

    /// GV100 CE, PFIFO and PMC registers as the CE map code sees them. Every write is logged
    /// with the `NV_PMC_ENABLE` value at that moment. A preempt of a runlist in `stuck` never
    /// completes.
    struct CeHw {
        boot0: u32,
        ioctrl: u32,
        fuse: u32,
        pmc: u32,
        map: [u32; GV100_CE_MAP_WORDS],
        sched: u32,
        preempt: u32,
        stuck: u32,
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
                sched: 0,
                preempt: 0,
                stuck: 0,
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
                PFIFO_SCHED_DISABLE => self.sched,
                PFIFO_RUNLIST_PREEMPT => self.preempt,
                a => map_slot(a).map_or(0, |i| self.map[i]),
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                PMC_ENABLE => self.pmc = value,
                PFIFO_SCHED_DISABLE => self.sched = value,
                PFIFO_RUNLIST_PREEMPT => self.preempt = value & self.stuck,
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

    /// The physical V100 PTOP snapshot `engine_cache_vectors.rs` carries.
    fn v100_engines() -> Gv100CeEngines {
        #[allow(dead_code)]
        mod vectors {
            include!("../mmu/engine_cache_vectors.rs");
        }
        Gv100CeEngines::from_device_info(vectors::V100.2.iter().copied())
    }

    const ADDR: u32 = 0x0000_0100; // 0000:01:00.0

    #[test]
    fn ptop_gives_ce_reset_bits_and_switch_runlists() {
        let engines = v100_engines();
        // CE0..CE8 reset bits are not in LCE order: CE2..CE5 use bits 21..24, CE6..CE8 9..11.
        assert_eq!(
            engines.reset_bits,
            [6, 7, 21, 22, 23, 24, 9, 10, 11].map(Some)
        );
        // GR + CE0/CE1 on runlist 0, CE2..CE8 on runlists 6..12 (as stock stops them in [T]).
        assert_eq!(engines.runlist_mask, 0x1fc1);
        let mut pmc_bits = 0u32;
        for bit in engines.reset_bits.into_iter().flatten() {
            pmc_bits |= 1 << bit;
        }
        assert_eq!(pmc_bits, PMC_ENABLE_ALL_CE);
        // An unreadable table yields nothing.
        assert_eq!(
            Gv100CeEngines::from_device_info([0xbadf_1100; 64]),
            Gv100CeEngines {
                reset_bits: [None; 9],
                runlist_mask: 0,
                complete: false,
            }
        );
        assert!(engines.complete);
        // A PRI error mid-table: whatever was decoded before it is kept, but incomplete.
        mod vectors2 {
            #![allow(dead_code)]
            include!("../mmu/engine_cache_vectors.rs");
        }
        let words = vectors2::V100.2;
        let cut = words
            .iter()
            .position(|&w| w & 3 == 3 && w != words[0])
            .unwrap()
            + 8;
        let partial = Gv100CeEngines::from_device_info(words.iter().enumerate().map(|(i, &w)| {
            if i < cut {
                w
            } else {
                0xbadf_1100
            }
        }));
        assert!(!partial.complete);
        assert_ne!(
            partial.runlist_mask, 0,
            "the cut falls after a decoded engine"
        );
        // The table ending cleanly without listing every engine is incomplete too.
        let short = Gv100CeEngines::from_device_info(words.iter().take(cut).copied());
        assert!(!short.complete);
    }

    #[test]
    fn bringup_on_adapter_card_keeps_record_0_although_minion_booted() {
        // Warm from stock: record 0 in the registers. MINION booted, no link trained.
        let mut hw = CeHw::sxm2(map_of(0));
        let cache = Gv100CeTopologyCache::new();
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, true, |_| {}).unwrap();
        let Gv100CeBringup::AutoConfig {
            choice,
            cached,
            changed,
        } = out
        else {
            panic!("{out:?}");
        };
        assert_eq!(
            (choice.index(), choice.matched(), cached, changed),
            (0, true, None, false)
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
        assert_eq!(cache.lookup(ADDR), Some(Gv100CeTopology::EMPTY));

        // Cold, after a previous owner left the 1:1 map: record 0 with the CEs held in reset.
        let mut hw = CeHw::sxm2([0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0]);
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, false, |_| {}).unwrap();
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
    fn bringup_takes_the_cached_record() {
        let cache = Gv100CeTopologyCache::new();
        assert!(cache.store(ADDR, &GV100_CE_AUTOCONFIG[13].key()));
        let mut hw = CeHw::sxm2(map_of(0));
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, true, |_| {}).unwrap();
        assert!(matches!(
            out,
            Gv100CeBringup::AutoConfig { cached: Some(13), changed: true, choice }
                if choice.index() == 13
        ));
        assert_eq!(hw.map, map_of(13));
        assert_eq!(gv100_ce_bringup_choice(&cache, Some(ADDR)).index(), 13);
        // Another GPU's entry does not leak.
        assert_eq!(gv100_ce_bringup_choice(&cache, Some(ADDR + 1)).index(), 0);
        assert_eq!(gv100_ce_bringup_choice(&cache, None).index(), 0);
    }

    #[test]
    fn bringup_without_nvlink_writes_nothing() {
        // V100-PCIE: every link fused off, MINION not booted.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.fuse = GV100_ALL_NVLINKS_MASK;
        let cache = Gv100CeTopologyCache::new();
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, false, |_| {}).unwrap();
        assert_eq!(out, Gv100CeBringup::Skipped);
        assert_eq!(hw.n, 0);
        assert_eq!(cache.lookup(ADDR), None);
        // Fused off but MINION reported booted: record 0 as before #500.
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, true, |_| {}).unwrap();
        assert_eq!(out, Gv100CeBringup::FusedOff { changed: false });
        assert_eq!(hw.map, map_of(0));
        assert_eq!(cache.lookup(ADDR), None);
        // SXM2 with the nvlink=0 module option.
        let mut hw = CeHw::sxm2([0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0]);
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), false, false, |_| {}).unwrap();
        assert_eq!((out, hw.n), (Gv100CeBringup::Skipped, 0));
        // No IOCTRL, and not a GV100.
        hw.ioctrl = 0xbadf_1000;
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, false, |_| {}).unwrap();
        assert_eq!((out, hw.n), (Gv100CeBringup::Skipped, 0));
        let mut hw = CeHw::sxm2(map_of(0));
        hw.boot0 = 0x1360_00a1;
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, true, |_| {}).unwrap();
        assert_eq!((out, hw.n), (Gv100CeBringup::Skipped, 0));
    }

    #[test]
    fn prebond_writes_the_bringup_record_only_while_ce_are_disabled() {
        // Stock unloaded from an adapter card: CE bits clear, record 0 left behind. The
        // bring-up record is record 0 too, so nothing is written (master wrote the NVLink map).
        let mut hw = CeHw::sxm2(map_of(0));
        hw.pmc = 0x4200_1120;
        assert!(!prebond_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[0]));
        assert_eq!(hw.n, 0);
        // A cached mesh record is bonded while the CEs are still disabled.
        assert!(prebond_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13]));
        assert_eq!(hw.map, map_of(13));
        assert_eq!(hw.pmc, 0x4200_1120);
        assert!(!prebond_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13]));
        // The later bring-up configure then needs no CE reset.
        let mut delays = 0;
        let changed =
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {
                delays += 1
            })
            .unwrap();
        assert_eq!((changed, delays), (false, 0));
        // CEs running: never touch the map here.
        let mut hw = CeHw::sxm2(map_of(0));
        assert!(!prebond_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13]));
        assert_eq!(hw.n, 0);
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
        // The first full map is written with the CEs in reset, the second (prod sequence)
        // with them running again.
        let pmc_at: [u32; 26] = core::array::from_fn(|i| hw.map_writes().nth(i).unwrap().2);
        assert!(pmc_at[..13].iter().all(|&p| p & PMC_ENABLE_ALL_CE == 0));
        assert!(pmc_at[13..]
            .iter()
            .all(|&p| p & PMC_ENABLE_ALL_CE == PMC_ENABLE_ALL_CE));
        assert_eq!(hw.map_writes().count(), 26);
        // A GRCE difference alone also counts as a change.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.map[10] = 0;
        assert!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {})
                .unwrap()
        );
        // NV_PMC_ENABLE unreadable while the map must change: fail closed, write nothing.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.pmc = u32::MAX;
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], |_| {}),
            Err(NvStatus(0x40))
        );
        assert_eq!(hw.n, 0);
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &GV100_CE_AUTOCONFIG[13].key());
        assert!(gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, true, |_| {}).is_err());
        assert_eq!(hw.n, 0);
        // Already programmed: no CE reset.
        let mut hw = CeHw::sxm2(map_of(0));
        let changed =
            reset_and_configure_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[0], |_| {}).unwrap();
        assert!(!changed);
        assert_eq!(hw.pmc_writes(), 0);
    }

    /// GPU 0's view of a DGX-1V hybrid cube mesh: peers 0x100 and 0x200 with one link,
    /// 0x300 and 0x400 with two.
    fn dgx1_gpu0_links() -> [crate::gpu::nvlink::NvlinkLiveLinkInfo; 6] {
        let link = |active, remote_gpu_id| crate::gpu::nvlink::NvlinkLiveLinkInfo {
            active,
            remote_gpu_id,
            remote_link: 0,
        };
        [
            link(true, 0x100),
            link(true, 0x200),
            link(true, 0x300),
            link(true, 0x300),
            link(true, 0x400),
            link(true, 0x400),
        ]
    }

    #[test]
    fn peer_key_counts_only_links_still_up() {
        // The saved table says all six links are up, but links 4 and 5 (to 0x400) dropped
        // since training: the key is the remaining three peers, not the 8-GPU mesh.
        let key = Gv100CeTopology::from_live_links(&dgx1_gpu0_links(), |_| true, |link| link < 4);
        assert_eq!((key.max_links_per_peer, key.num_peers), (2, 3));
        assert_ne!(gv100_ce_autoconfig_match(&key), Some(13));
        // The live state: ACTIVE only, never a PRI error word or a failed read.
        let mut regs = MockRegs::new();
        regs.dlpl_state = [LINK_STATE_ACTIVE, LINK_STATE_SWCFG, 0, 0, 0, 0];
        assert!(link_is_active(&mut regs, 0));
        assert!(!link_is_active(&mut regs, 1));
        assert!(!link_is_active(&mut regs, 2));
        assert!(!link_is_active(&mut regs, 6));
        struct PriDlpl;
        impl RegisterIo for PriDlpl {
            fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
                Ok(0xbadf_1203)
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }
        assert!(!link_is_active(&mut PriDlpl, 0));
    }

    #[test]
    fn peer_key_from_live_links() {
        let live = |gpu: u32| gpu != 0x900;
        let mesh = Gv100CeTopology::from_live_links(&dgx1_gpu0_links(), live, |_| true);
        assert_eq!(
            (mesh.max_links_per_peer, mesh.num_peers, mesh.symmetric),
            (2, 4, false)
        );
        assert_eq!(gv100_ce_autoconfig_match(&mesh), Some(13));
        // Links to a GPU that is no longer live, inactive links and empty slots do not count.
        let mut links = dgx1_gpu0_links();
        links[4].remote_gpu_id = 0x900;
        links[5].active = false;
        let key = Gv100CeTopology::from_live_links(&links, live, |_| true);
        assert_eq!((key.max_links_per_peer, key.num_peers), (2, 3));
        let none = [crate::gpu::nvlink::NvlinkLiveLinkInfo::default(); 6];
        assert_eq!(
            Gv100CeTopology::from_live_links(&none, live, |_| true),
            Gv100CeTopology::EMPTY
        );
        // NV6 pair.
        let nv6 = [crate::gpu::nvlink::NvlinkLiveLinkInfo {
            active: true,
            remote_gpu_id: 0x200,
            remote_link: 0,
        }; 6];
        let key = Gv100CeTopology::from_live_links(&nv6, live, |_| true);
        assert_eq!(gv100_ce_autoconfig_match(&key), Some(8));
    }

    #[test]
    fn switch_from_record_0_to_13_writes_in_stock_order_and_pulses_only_new_lces() {
        let mut hw = CeHw::sxm2(map_of(0));
        hw.sched = 1 << 3; // NVENC's runlist was already disabled by someone else.
        let engines = v100_engines();
        let out = switch_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], 0, &engines, |_| {});
        // New PCEs 0, 5, 6, 7 -> LCE 2, 5, 6, 7; GRCE 1 shares LCE 5.
        assert_eq!(
            out,
            Gv100CeSwitch::Switched {
                pulsed: 0b1110_0110
            }
        );
        assert_eq!(hw.map, map_of(13));
        let mut want = [(0u32, 0u32); 64];
        let mut n = 0;
        let mut push = |w: (u32, u32)| {
            want[n] = w;
            n += 1;
        };
        let mut sched = 1 << 3;
        for runlist in [0, 6, 7, 8, 9, 10, 11, 12] {
            sched |= 1 << runlist;
            push((PFIFO_SCHED_DISABLE, sched));
            push((PFIFO_RUNLIST_PREEMPT, 1 << runlist));
        }
        push((CE_GRCE_CONFIG_0, 0));
        push((CE_GRCE_CONFIG_1, 0));
        for (pce, lce) in [2, 3, 4, 4, 5, 5, 6, 7, 0xf].into_iter().enumerate() {
            push((CE_PCE2LCE_CONFIG_BASE + 4 * pce as u32, lce));
        }
        push((CE_GRCE_CONFIG_0, 0x4000_0004));
        push((CE_GRCE_CONFIG_1, 0x4000_0005));
        // Stock order: LCE 2 (PCE 0), LCE 5 (PCE 5) then GRCE 1, LCE 6, LCE 7.
        for bit in [21, 24, 7, 9, 10] {
            push((PMC_ENABLE, PMC_RUNNING & !(1 << bit)));
            push((PMC_ENABLE, PMC_RUNNING));
        }
        push((PFIFO_SCHED_DISABLE, 1 << 3));
        let got: [(u32, u32); 64] =
            core::array::from_fn(|i| hw.log.get(i).map_or((0, 0), |&(o, v, _)| (o, v)));
        assert_eq!(&got[..hw.n], &want[..n]);
        assert_eq!(hw.sched, 1 << 3);
    }

    #[test]
    fn switch_to_the_same_record_touches_nothing() {
        for record in [0, 13] {
            let mut hw = CeHw::sxm2(map_of(record));
            let out = switch_gv100_ce_pce2lce(
                &mut hw,
                &GV100_CE_AUTOCONFIG[record],
                0,
                &v100_engines(),
                |_| {},
            );
            assert_eq!((out, hw.n), (Gv100CeSwitch::Unchanged, 0));
        }
        // An unreadable map is never rewritten.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.map[4] = 0xbadf_5040;
        let out = switch_gv100_ce_pce2lce(
            &mut hw,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        assert_eq!((out, hw.n), (Gv100CeSwitch::Unreadable, 0));
    }

    #[test]
    fn preempt_timeout_aborts_the_switch_and_keeps_the_map() {
        let mut hw = CeHw::sxm2(map_of(0));
        hw.sched = 1 << 3;
        hw.stuck = 1 << 7; // the scrubber's runlist (LCE 3) never preempts
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &Gv100CeTopology::EMPTY);
        let mesh = Gv100CeTopology::from_live_links(&dgx1_gpu0_links(), |_| true, |_| true);
        let mut polls = 0u32;
        let update =
            gv100_ce_peer_update(&mut hw, &cache, Some(ADDR), &mesh, &v100_engines(), |_| {
                polls += 1
            });
        assert_eq!(update.choice.index(), 13);
        assert_eq!(update.switch, Gv100CeSwitch::PreemptTimeout { runlist: 7 });
        assert!(!update.changed());
        assert_eq!(polls, CE_SWITCH_PREEMPT_POLLS);
        assert_eq!(hw.map, map_of(0), "map untouched");
        assert_eq!(hw.pmc_writes(), 0, "no CE reset");
        assert_eq!(hw.map_writes().count(), 0);
        assert_eq!(
            hw.sched,
            1 << 3,
            "only the bits this switch set are cleared"
        );
        // The cache still says record 0, so the next update tries again.
        assert_eq!(cache.lookup(ADDR), Some(Gv100CeTopology::EMPTY));
        hw.stuck = 0;
        let update =
            gv100_ce_peer_update(&mut hw, &cache, Some(ADDR), &mesh, &v100_engines(), |_| {});
        assert!(update.changed());
        assert_eq!(cache.lookup(ADDR), Some(GV100_CE_AUTOCONFIG[13].key()));
    }

    #[test]
    fn switch_with_a_pulse_target_held_in_reset_touches_nothing() {
        // CE6 is already disabled (someone else holds it in reset): a pulse would re-enable
        // it, so the switch must not start.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.pmc = PMC_RUNNING & !(1 << 9);
        let out = switch_gv100_ce_pce2lce(
            &mut hw,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        assert_eq!((out, hw.n), (Gv100CeSwitch::Unreadable, 0));
        // An unreadable NV_PMC_ENABLE is never written back.
        hw.pmc = u32::MAX;
        let out = switch_gv100_ce_pce2lce(
            &mut hw,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        assert_eq!((out, hw.n), (Gv100CeSwitch::Unreadable, 0));
    }

    #[test]
    fn switch_with_an_incomplete_ptop_table_touches_nothing() {
        // No reset pulse is missing here, but the runlists to stop are not known.
        let mut engines = v100_engines();
        engines.complete = false;
        let mut hw = CeHw::sxm2(map_of(0));
        let out = switch_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], 0, &engines, |_| {});
        assert_eq!((out, hw.n), (Gv100CeSwitch::Unreadable, 0));
    }

    #[test]
    fn switch_pulses_from_the_validated_pmc_value() {
        // NV_PMC_ENABLE reads all ones once the map is written: every pulse is still
        // written and restores the value read before the bracket, but none is confirmed.
        struct FlakyPmc(CeHw);
        impl RegisterIo for FlakyPmc {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let mapped = self.0.map[10] == 0x4000_0005;
                if offset == PMC_ENABLE && mapped {
                    return Ok(u32::MAX);
                }
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.write32(offset, value)
            }
        }
        let mut hw = FlakyPmc(CeHw::sxm2(map_of(0)));
        let out = switch_gv100_ce_pce2lce(
            &mut hw,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        assert_eq!(
            out,
            Gv100CeSwitch::PulseUnverified {
                pulsed: 0b1110_0110,
                unverified: 0b1110_0110
            }
        );
        assert_eq!(hw.0.pmc_writes(), 10);
        assert_eq!(hw.0.pmc, PMC_RUNNING);
        assert!(hw
            .0
            .writes()
            .iter()
            .filter(|&&(o, _, _)| o == PMC_ENABLE)
            .all(|&(_, v, _)| v != u32::MAX
                && v & !PMC_ENABLE_ALL_CE == PMC_RUNNING & !PMC_ENABLE_ALL_CE));
    }

    /// [`CeHw`] whose reads of `offset` return a real `Err` once `armed` says so: after
    /// `healthy` successful reads of it, and (with `after_map`) only once the new map's last
    /// GRCE word is in place.
    struct FailingRead {
        hw: CeHw,
        offset: u32,
        healthy: u32,
        after_map: bool,
        failed: u32,
    }

    impl FailingRead {
        fn new(hw: CeHw, offset: u32, healthy: u32, after_map: bool) -> Self {
            Self {
                hw,
                offset,
                healthy,
                after_map,
                failed: 0,
            }
        }
    }

    impl RegisterIo for FailingRead {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let mapped = !self.after_map || self.hw.map[10] == 0x4000_0005;
            if offset == self.offset && mapped {
                if self.healthy == 0 {
                    self.failed += 1;
                    return Err(NvStatus(0x40));
                }
                self.healthy -= 1;
            }
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.hw.write32(offset, value)
        }
    }

    fn mesh_key() -> Gv100CeTopology {
        Gv100CeTopology::from_live_links(&dgx1_gpu0_links(), |_| true, |_| true)
    }

    #[test]
    fn preempt_poll_read_error_aborts_and_restores_scheduling() {
        let mut hw = CeHw::sxm2(map_of(0));
        hw.sched = 1 << 3;
        let mut io = FailingRead::new(hw, PFIFO_RUNLIST_PREEMPT, 0, false);
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &Gv100CeTopology::EMPTY);
        let update = gv100_ce_peer_update(
            &mut io,
            &cache,
            Some(ADDR),
            &mesh_key(),
            &v100_engines(),
            |_| {},
        );
        assert!(io.failed > 0);
        assert_eq!(update.switch, Gv100CeSwitch::PreemptTimeout { runlist: 0 });
        assert!(!update.changed());
        assert_eq!(io.hw.map, map_of(0));
        assert_eq!(io.hw.pmc_writes(), 0);
        assert_eq!(
            io.hw.sched,
            1 << 3,
            "the switch's own SCHED_DISABLE bit is cleared"
        );
        assert_eq!(cache.lookup(ADDR), Some(Gv100CeTopology::EMPTY));
    }

    #[test]
    fn pmc_flush_read_error_after_the_map_write_is_not_a_switch() {
        let mut hw = CeHw::sxm2(map_of(0));
        hw.sched = 1 << 3;
        let mut io = FailingRead::new(hw, PMC_ENABLE, 0, true);
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &Gv100CeTopology::EMPTY);
        let update = gv100_ce_peer_update(
            &mut io,
            &cache,
            Some(ADDR),
            &mesh_key(),
            &v100_engines(),
            |_| {},
        );
        assert!(io.failed > 0);
        assert!(
            !matches!(update.switch, Gv100CeSwitch::Switched { .. }),
            "{:?}",
            update.switch
        );
        assert_eq!(
            update.switch,
            Gv100CeSwitch::PulseUnverified {
                pulsed: 0b1110_0110,
                unverified: 0b1110_0110
            }
        );
        assert!(
            update.changed(),
            "the registers changed: CE facts must be refreshed"
        );
        assert_eq!(io.hw.map, map_of(13));
        assert_eq!(
            cache.lookup(ADDR),
            Some(Gv100CeTopology::EMPTY),
            "cache keeps record 0"
        );
        // Every engine pulsed is back on and scheduling is restored.
        assert_eq!(io.hw.pmc, PMC_RUNNING);
        assert_eq!(io.hw.sched, 1 << 3);
        // The next pass, with reads healthy again, repeats the switch although the map
        // already holds record 13: bracket, map, the same five pulses, then the cache.
        let mut hw = io.hw;
        hw.n = 0;
        let update = gv100_ce_peer_update(
            &mut hw,
            &cache,
            Some(ADDR),
            &mesh_key(),
            &v100_engines(),
            |_| {},
        );
        assert_eq!(
            update.switch,
            Gv100CeSwitch::Switched {
                pulsed: 0b1110_0110
            }
        );
        assert_eq!(hw.pmc_writes(), 10);
        assert!(hw
            .writes()
            .iter()
            .any(|&(o, _, _)| o == PFIFO_RUNLIST_PREEMPT));
        assert_eq!((hw.map, hw.sched), (map_of(13), 1 << 3));
        assert_eq!(cache.lookup(ADDR), Some(GV100_CE_AUTOCONFIG[13].key()));
        // Once confirmed, a further pass touches nothing.
        hw.n = 0;
        let update = gv100_ce_peer_update(
            &mut hw,
            &cache,
            Some(ADDR),
            &mesh_key(),
            &v100_engines(),
            |_| {},
        );
        assert_eq!((update.switch, hw.n), (Gv100CeSwitch::Unchanged, 0));
    }

    #[test]
    fn unconfirmed_lces_are_hidden_from_the_ce_facts() {
        use crate::rmapi::providers::kernel_ce::CeMapping;
        let facts = |words: &[u32; GV100_CE_MAP_WORDS]| {
            let mapping = CeMapping::from_registers_for_arch([0x140, 0, 0xa1], words).unwrap();
            !mapping.stubbed() & 0x1ff
        };
        let mut words = map_of(13);
        assert_eq!(facts(&words), 0xff);
        // 0 -> 13 with no pulse confirmed: only LCE 0 (GRCE sharing LCE 4), 3 (the scrubber's)
        // and 4 (its PCEs needed no pulse) stay offered.
        mask_unconfirmed_lces(&mut words, 0b1110_0110);
        assert_eq!(facts(&words), 0b0001_1001);
        // Every remaining word is still the record's own or unassigned.
        for (i, (&w, &r)) in words.iter().zip(map_of(13).iter()).enumerate() {
            assert!(w == r || (i < 9 && w == 0xf) || (i >= 9 && w == r & !CE_GRCE_SHARED));
        }
        // Nothing unconfirmed: unchanged.
        let mut words = map_of(13);
        mask_unconfirmed_lces(&mut words, 0);
        assert_eq!(words, map_of(13));
    }

    #[test]
    fn a_grce_sharing_an_unconfirmed_lce_is_hidden() {
        use crate::rmapi::providers::kernel_ce::CeMapping;
        let present = |words: &[u32; GV100_CE_MAP_WORDS]| {
            let mapping = CeMapping::from_registers_for_arch([0x140, 0, 0xa1], words).unwrap();
            !mapping.stubbed() & 0x1ff
        };
        // Record 13: GRCE 0 shares LCE 4, GRCE 1 shares LCE 5. Only LCE 4 is unconfirmed: GRCE
        // 0 has no PCE of its own, so it must go with LCE 4. GRCE 1 stays.
        let mut words = map_of(13);
        mask_unconfirmed_lces(&mut words, 1 << 4);
        assert_eq!(words[9] & CE_GRCE_SHARED, 0);
        assert_eq!(words[10], map_of(13)[10]);
        assert_eq!(present(&words), 0b1110_1110);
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

    #[test]
    fn switch_refuses_pri_error_snapshots_before_any_write() {
        // PFIFO_SCHED_DISABLE reads a PRI error word: never written back with a bit set.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.sched = 0xbadf_1100;
        let out = switch_gv100_ce_pce2lce(
            &mut hw,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        assert_eq!((out, hw.n), (Gv100CeSwitch::Unreadable, 0));
        // NV_PMC_ENABLE reads a PRI error word on a transition that needs no pulse (record 1
        // to 3 only moves or drops PCEs): still refused.
        let mut hw = CeHw::sxm2(map_of(1));
        hw.pmc = 0xbadf_1100;
        let out =
            switch_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[3], 0, &v100_engines(), |_| {});
        assert_eq!((out, hw.n), (Gv100CeSwitch::Unreadable, 0));
    }

    #[test]
    fn preempt_poll_pri_error_word_aborts_and_restores_scheduling() {
        struct PriPreempt(CeHw);
        impl RegisterIo for PriPreempt {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == PFIFO_RUNLIST_PREEMPT {
                    return Ok(0xbad0_0000);
                }
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.write32(offset, value)
            }
        }
        let mut hw = CeHw::sxm2(map_of(0));
        hw.sched = 1 << 3;
        let mut io = PriPreempt(hw);
        let out = switch_gv100_ce_pce2lce(
            &mut io,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        assert_eq!(out, Gv100CeSwitch::PreemptTimeout { runlist: 0 });
        assert_eq!(io.0.map, map_of(0));
        assert_eq!(io.0.map_writes().count(), 0);
        assert_eq!(io.0.pmc_writes(), 0);
        assert_eq!(io.0.sched, 1 << 3);
    }

    /// [`CeHw`] whose `NV_PMC_ENABLE` reads fail while `armed` once a pulse has been written
    /// (since `n` was last cleared): the flush reads, not the snapshot before the bracket.
    struct FlushFails {
        hw: CeHw,
        armed: bool,
    }

    impl RegisterIo for FlushFails {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == PMC_ENABLE && self.armed && self.hw.pmc_writes() > 0 {
                return Err(NvStatus(0x40));
            }
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.hw.write32(offset, value)
        }
    }

    #[test]
    fn unconfirmed_pulses_survive_a_change_of_target() {
        // Record 0 -> 5 with every flush read failing: LCE 2 (PCE 0) and LCE 1 (PCE 5) are
        // written but unconfirmed.
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &Gv100CeTopology::EMPTY);
        let mut io = FlushFails {
            hw: CeHw::sxm2(map_of(0)),
            armed: true,
        };
        let key5 = GV100_CE_AUTOCONFIG[5].key();
        let update =
            gv100_ce_peer_update(&mut io, &cache, Some(ADDR), &key5, &v100_engines(), |_| {});
        assert_eq!(
            update.switch,
            Gv100CeSwitch::PulseUnverified {
                pulsed: 0b110,
                unverified: 0b110
            }
        );
        assert_eq!(update.unconfirmed, 0b110);
        assert_eq!(cache.unconfirmed_lces(ADDR), 0b110);
        assert_eq!(io.hw.map, map_of(5));
        // The topology changes before the next pass: record 11. PCE 0 already holds LCE 2 in
        // the live map, so the switch itself pulses only LCE 6 and LCE 0. Flushes fail again:
        // LCE 1 and 2 must still be reported, not dropped.
        let key11 = GV100_CE_AUTOCONFIG[11].key();
        io.hw.n = 0;
        let update =
            gv100_ce_peer_update(&mut io, &cache, Some(ADDR), &key11, &v100_engines(), |_| {});
        assert_eq!(update.choice.index(), 11);
        match update.switch {
            Gv100CeSwitch::PulseUnverified { unverified, .. } => {
                assert_eq!(unverified & 0b110, 0b110, "{:?}", update.switch)
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(update.unconfirmed & 0b110, 0b110, "still hidden");
        assert_eq!(cache.lookup(ADDR), Some(Gv100CeTopology::EMPTY));
        // Reads healthy again: the pass that confirms must pulse LCE 1 and 2 as well, and only
        // then report a switch and cache record 11.
        io.armed = false;
        io.hw.n = 0;
        let update =
            gv100_ce_peer_update(&mut io, &cache, Some(ADDR), &key11, &v100_engines(), |_| {});
        match update.switch {
            Gv100CeSwitch::Switched { pulsed } => assert_eq!(pulsed & 0b110, 0b110, "{pulsed:#b}"),
            other => panic!("{other:?}"),
        }
        assert_eq!((update.unconfirmed, cache.unconfirmed_lces(ADDR)), (0, 0));
        assert_eq!(cache.lookup(ADDR), Some(key11));
        assert_eq!(io.hw.map, map_of(11));
        // Nothing pending any more.
        io.hw.n = 0;
        let update =
            gv100_ce_peer_update(&mut io, &cache, Some(ADDR), &key11, &v100_engines(), |_| {});
        assert_eq!((update.switch, io.hw.n), (Gv100CeSwitch::Unchanged, 0));
    }

    #[test]
    fn unconfirmed_lces_survive_a_target_change_with_healthy_reads() {
        // 0 -> 5 unconfirmed, then 5 -> 11 with healthy reads: the old LCE 1/2 pulses run
        // again in that pass (the target's own pulses are LCE 0 and 6).
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &Gv100CeTopology::EMPTY);
        let mut io = FlushFails {
            hw: CeHw::sxm2(map_of(0)),
            armed: true,
        };
        let key5 = GV100_CE_AUTOCONFIG[5].key();
        gv100_ce_peer_update(&mut io, &cache, Some(ADDR), &key5, &v100_engines(), |_| {});
        io.armed = false;
        let key11 = GV100_CE_AUTOCONFIG[11].key();
        let update =
            gv100_ce_peer_update(&mut io, &cache, Some(ADDR), &key11, &v100_engines(), |_| {});
        assert_eq!(
            update.switch,
            Gv100CeSwitch::Switched { pulsed: 0b100_0111 }
        );
    }

    #[test]
    fn bringup_resets_every_ce_while_a_pulse_is_unconfirmed() {
        // A phase-2 switch to record 13 left LCE 2 unconfirmed; the GPU is brought up again
        // (cache holds record 0, the map already matches): the CEs are still held in reset
        // once, and the set is cleared.
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &Gv100CeTopology::EMPTY);
        assert!(cache.set_unconfirmed_lces(ADDR, 1 << 2));
        let mut hw = CeHw::sxm2(map_of(0));
        let out = gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, true, |_| {}).unwrap();
        assert!(matches!(
            out,
            Gv100CeBringup::AutoConfig { changed: false, .. }
        ));
        assert_eq!(hw.pmc_writes(), 2);
        assert_eq!(hw.pmc, PMC_RUNNING);
        assert_eq!(cache.unconfirmed_lces(ADDR), 0);
        // Without one, nothing is reset.
        hw.n = 0;
        gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, true, |_| {}).unwrap();
        assert_eq!(hw.pmc_writes(), 0);
        // A reset that does not read back keeps the set.
        assert!(cache.set_unconfirmed_lces(ADDR, 1 << 2));
        let mut io = PmcAfterWrite {
            hw: CeHw::sxm2(map_of(0)),
            value: 0xbadf_1100,
        };
        assert!(gv100_ce_bringup(&mut io, &cache, Some(ADDR), true, true, |_| {}).is_err());
        assert_eq!(cache.unconfirmed_lces(ADDR), 1 << 2);
    }

    #[test]
    fn unconfirmed_lce_is_checked_before_the_bracket() {
        // LCE 6 is unconfirmed and the hardware already holds the target. PTOP gives it no
        // reset bit: refused before anything is written, not silently skipped.
        let mut hw = CeHw::sxm2(map_of(13));
        let mut engines = v100_engines();
        engines.reset_bits[6] = None;
        let out =
            switch_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], 1 << 6, &engines, |_| {});
        assert_eq!((out, hw.n), (Gv100CeSwitch::NoResetBit { lce: 6 }, 0));
        // Its engine (CE6, bit 9) is off: an earlier pulse of ours whose "on" write was lost,
        // so the bracket turns it back on rather than refusing forever.
        let mut hw = CeHw::sxm2(map_of(13));
        hw.pmc = PMC_RUNNING & !(1 << 9);
        let out = switch_gv100_ce_pce2lce(
            &mut hw,
            &GV100_CE_AUTOCONFIG[13],
            1 << 6,
            &v100_engines(),
            |_| {},
        );
        assert_eq!(out, Gv100CeSwitch::Switched { pulsed: 1 << 6 });
        assert_eq!(hw.pmc, PMC_RUNNING);
        // An engine off outside the set is left alone (CE7, bit 10: nothing pulses it).
        let mut hw = CeHw::sxm2(map_of(13));
        hw.pmc = PMC_RUNNING & !(1 << 10);
        let out = switch_gv100_ce_pce2lce(
            &mut hw,
            &GV100_CE_AUTOCONFIG[13],
            1 << 6,
            &v100_engines(),
            |_| {},
        );
        assert_eq!(out, Gv100CeSwitch::Switched { pulsed: 1 << 6 });
        assert_eq!(hw.pmc, PMC_RUNNING & !(1 << 10));
        // An engine to pulse that is off but not in the set (0 -> 13 pulses LCE 2, CE2 bit 21)
        // is someone else's: refused before any write.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.pmc = PMC_RUNNING & !(1 << 21);
        let out = switch_gv100_ce_pce2lce(
            &mut hw,
            &GV100_CE_AUTOCONFIG[13],
            1 << 6,
            &v100_engines(),
            |_| {},
        );
        assert_eq!((out, hw.n), (Gv100CeSwitch::Unreadable, 0));
    }

    /// [`CeHw`] that, while `armed`, fails `NV_PMC_ENABLE` reads once a pulse was written and
    /// drops (with an error) every `NV_PMC_ENABLE` write that would turn a CE bit back on.
    struct LostOnWrite {
        hw: CeHw,
        armed: bool,
    }

    impl RegisterIo for LostOnWrite {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == PMC_ENABLE && self.armed && self.hw.pmc_writes() > 0 {
                return Err(NvStatus(0x40));
            }
            self.hw.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == PMC_ENABLE && self.armed && value & !self.hw.pmc & PMC_ENABLE_ALL_CE != 0 {
                return Err(NvStatus(0x40));
            }
            self.hw.write32(offset, value)
        }
    }

    #[test]
    fn failed_engine_on_write_is_not_a_confirmed_pulse() {
        // The "on" write of LCE 2's pulse fails although every flush read works: the engine is
        // still off, so the pulse is not confirmed.
        struct OnWriteFails(CeHw);
        impl RegisterIo for OnWriteFails {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == PMC_ENABLE && value & !self.0.pmc & PMC_ENABLE_ALL_CE != 0 {
                    return Err(NvStatus(0x40));
                }
                self.0.write32(offset, value)
            }
        }
        let mut io = OnWriteFails(CeHw::sxm2(map_of(0)));
        let out = switch_gv100_ce_pce2lce(
            &mut io,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        match out {
            Gv100CeSwitch::PulseUnverified { unverified, .. } => {
                assert_ne!(unverified & (1 << 2), 0, "{out:?}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn lost_engine_on_write_is_recovered_by_the_next_pass() {
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &Gv100CeTopology::EMPTY);
        let mut io = LostOnWrite {
            hw: CeHw::sxm2(map_of(0)),
            armed: true,
        };
        let update = gv100_ce_peer_update(
            &mut io,
            &cache,
            Some(ADDR),
            &mesh_key(),
            &v100_engines(),
            |_| {},
        );
        assert!(matches!(
            update.switch,
            Gv100CeSwitch::PulseUnverified { .. }
        ));
        assert_ne!(io.hw.pmc, PMC_RUNNING, "an engine was left off");
        // Healthy again: the next pass re-pulses the unconfirmed LCEs, turns every engine of
        // theirs back on and completes.
        io.armed = false;
        io.hw.n = 0;
        let update = gv100_ce_peer_update(
            &mut io,
            &cache,
            Some(ADDR),
            &mesh_key(),
            &v100_engines(),
            |_| {},
        );
        assert_eq!(
            update.switch,
            Gv100CeSwitch::Switched {
                pulsed: 0b1110_0110
            }
        );
        assert_eq!(io.hw.pmc, PMC_RUNNING);
        assert_eq!(update.unconfirmed, 0);
        assert_eq!(cache.lookup(ADDR), Some(GV100_CE_AUTOCONFIG[13].key()));
    }

    #[test]
    fn untracked_gpu_is_never_switched() {
        // No PCI address: an unconfirmed pulse could not be remembered, so the map is left.
        let cache = Gv100CeTopologyCache::new();
        let mut hw = CeHw::sxm2(map_of(0));
        let update =
            gv100_ce_peer_update(&mut hw, &cache, None, &mesh_key(), &v100_engines(), |_| {});
        assert_eq!((update.switch, hw.n), (Gv100CeSwitch::Untracked, 0));
        assert!(!update.changed());
        // Already holding the record is still Unchanged.
        let update = gv100_ce_peer_update(
            &mut hw,
            &cache,
            None,
            &Gv100CeTopology::EMPTY,
            &v100_engines(),
            |_| {},
        );
        assert_eq!((update.switch, hw.n), (Gv100CeSwitch::Unchanged, 0));
        // Every unconfirmed slot taken by other GPUs: same.
        for address in 1..=Gv100CeTopologyCache::SLOTS as u32 {
            assert!(cache.set_unconfirmed_lces(0x1000 + address, 1));
        }
        assert!(!cache.can_track_unconfirmed(ADDR));
        assert!(!cache.set_unconfirmed_lces(ADDR, 1));
        assert!(
            cache.set_unconfirmed_lces(ADDR, 0),
            "an empty set needs no slot"
        );
        let update = gv100_ce_peer_update(
            &mut hw,
            &cache,
            Some(ADDR),
            &mesh_key(),
            &v100_engines(),
            |_| {},
        );
        assert_eq!((update.switch, hw.n), (Gv100CeSwitch::Untracked, 0));
        // Clearing a set frees its slot.
        assert!(cache.set_unconfirmed_lces(0x1001, 0));
        assert_eq!(cache.unconfirmed_lces(0x1001), 0);
        assert!(cache.can_track_unconfirmed(ADDR));
        assert_eq!(cache.unconfirmed_lces(0x1002), 1);
    }

    #[test]
    fn sched_reread_error_in_resume_still_clears_the_switch_bits() {
        // After a completed switch: the first SCHED_DISABLE read (bracket entry) works, the
        // re-read in resume fails.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.sched = 1 << 3;
        let mut io = FailingRead::new(hw, PFIFO_SCHED_DISABLE, 1, false);
        let out = switch_gv100_ce_pce2lce(
            &mut io,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        assert!(io.failed > 0);
        assert_eq!(
            out,
            Gv100CeSwitch::Switched {
                pulsed: 0b1110_0110
            }
        );
        assert_eq!(io.hw.sched, 1 << 3, "no switch bit left disabled");
        // After a preempt timeout: same guarantee.
        let mut hw = CeHw::sxm2(map_of(0));
        hw.sched = 1 << 3;
        hw.stuck = 1 << 7;
        let mut io = FailingRead::new(hw, PFIFO_SCHED_DISABLE, 1, false);
        let out = switch_gv100_ce_pce2lce(
            &mut io,
            &GV100_CE_AUTOCONFIG[13],
            0,
            &v100_engines(),
            |_| {},
        );
        assert!(io.failed > 0);
        assert_eq!(out, Gv100CeSwitch::PreemptTimeout { runlist: 7 });
        assert_eq!(io.hw.sched, 1 << 3, "no switch bit left disabled");
        assert_eq!(io.hw.map, map_of(0));
    }

    #[test]
    fn switch_without_a_reset_bit_touches_nothing() {
        let mut hw = CeHw::sxm2(map_of(0));
        let mut engines = v100_engines();
        engines.reset_bits[6] = None;
        let out = switch_gv100_ce_pce2lce(&mut hw, &GV100_CE_AUTOCONFIG[13], 0, &engines, |_| {});
        assert_eq!((out, hw.n), (Gv100CeSwitch::NoResetBit { lce: 6 }, 0));
    }

    #[test]
    fn peer_update_8x_cube_moves_to_record_13_once() {
        // Phase 1 left record 0 and cached its key.
        let cache = Gv100CeTopologyCache::new();
        let mut hw = CeHw::sxm2([0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0]);
        gv100_ce_bringup(&mut hw, &cache, Some(ADDR), true, true, |_| {}).unwrap();
        assert_eq!(hw.map, map_of(0));
        hw.n = 0;
        let mesh = Gv100CeTopology::from_live_links(&dgx1_gpu0_links(), |_| true, |_| true);
        let update =
            gv100_ce_peer_update(&mut hw, &cache, Some(ADDR), &mesh, &v100_engines(), |_| {});
        assert_eq!((update.choice.index(), update.cached), (13, Some(0)));
        assert!(update.changed());
        assert_eq!(hw.map, map_of(13));
        assert_eq!(cache.lookup(ADDR), Some(GV100_CE_AUTOCONFIG[13].key()));
        // Training again with the same topology: no bracket, no write.
        hw.n = 0;
        let update =
            gv100_ce_peer_update(&mut hw, &cache, Some(ADDR), &mesh, &v100_engines(), |_| {});
        assert_eq!((update.switch, hw.n), (Gv100CeSwitch::Unchanged, 0));
    }

    #[test]
    fn peer_update_without_links_keeps_record_0() {
        // Two unbridged GV100s reach phase 2 with an empty key.
        let cache = Gv100CeTopologyCache::new();
        let mut hw = CeHw::sxm2(map_of(0));
        let update = gv100_ce_peer_update(
            &mut hw,
            &cache,
            Some(ADDR),
            &Gv100CeTopology::EMPTY,
            &v100_engines(),
            |_| {},
        );
        assert_eq!(update.choice.index(), 0);
        assert_eq!((update.switch, hw.n), (Gv100CeSwitch::Unchanged, 0));
    }

    #[test]
    fn sticky_cache_never_drops_an_exposed_lce() {
        for (i, cached) in GV100_CE_AUTOCONFIG.iter().enumerate() {
            for current in &GV100_CE_AUTOCONFIG {
                let cache = Gv100CeTopologyCache::new();
                assert!(cache.store(ADDR, &cached.key()));
                let choice = gv100_ce_bringup_choice(&cache, Some(ADDR));
                assert_eq!(
                    choice.record().expose_ce_mask & cached.expose_ce_mask,
                    cached.expose_ce_mask
                );
                let mut hw = CeHw::sxm2(map_of(i));
                let update = gv100_ce_peer_update(
                    &mut hw,
                    &cache,
                    Some(ADDR),
                    &current.key(),
                    &v100_engines(),
                    |_| {},
                );
                let exposed = update.choice.record().expose_ce_mask;
                assert_eq!(
                    exposed & cached.expose_ce_mask,
                    cached.expose_ce_mask,
                    "{i}"
                );
                // Whatever was exposed before stays backed in the registers.
                let mapping = crate::rmapi::providers::kernel_ce::CeMapping {
                    pce2lce: hw.map[..9].try_into().unwrap(),
                    grce: hw.map[9..].try_into().unwrap(),
                };
                assert_eq!(
                    !mapping.stubbed() & cached.expose_ce_mask,
                    cached.expose_ce_mask
                );
            }
        }
        // The mesh GPU whose peers went away keeps record 13.
        let cache = Gv100CeTopologyCache::new();
        cache.store(ADDR, &GV100_CE_AUTOCONFIG[13].key());
        let mut hw = CeHw::sxm2(map_of(13));
        let update = gv100_ce_peer_update(
            &mut hw,
            &cache,
            Some(ADDR),
            &Gv100CeTopology::EMPTY,
            &v100_engines(),
            |_| {},
        );
        assert_eq!(
            (update.choice.index(), update.switch),
            (13, Gv100CeSwitch::Unchanged)
        );
    }

    #[test]
    fn topology_cache_slots() {
        let cache = Gv100CeTopologyCache::default();
        assert_eq!(cache.lookup(7), None);
        for record in &GV100_CE_AUTOCONFIG {
            let key = record.key();
            assert_eq!(key.packed().map(Gv100CeTopology::from_packed), Some(key));
        }
        assert_eq!(
            Gv100CeTopology {
                num_peers: 256,
                ..Gv100CeTopology::EMPTY
            }
            .packed(),
            None
        );
        // Address 0 (domain 0, bus 0) is a valid key, distinct from an empty slot.
        assert!(cache.store(0, &GV100_CE_AUTOCONFIG[5].key()));
        assert_eq!(cache.lookup(0), Some(GV100_CE_AUTOCONFIG[5].key()));
        assert!(cache.store(0, &GV100_CE_AUTOCONFIG[13].key()));
        assert_eq!(cache.lookup(0), Some(GV100_CE_AUTOCONFIG[13].key()));
        for address in 1..Gv100CeTopologyCache::SLOTS as u32 {
            assert!(cache.store(address, &Gv100CeTopology::EMPTY));
        }
        assert!(!cache.store(0xffff, &Gv100CeTopology::EMPTY), "full");
        assert_eq!(cache.lookup(0xffff), None);
        assert!(
            cache.store(3, &GV100_CE_AUTOCONFIG[8].key()),
            "replacing still works"
        );
        assert_eq!(cache.lookup(3), Some(GV100_CE_AUTOCONFIG[8].key()));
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
