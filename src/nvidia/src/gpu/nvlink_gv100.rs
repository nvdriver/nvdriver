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
/// `NV_PNVL_SL0_SLSM_STATUS_TX` (`_nv038130rm`: primary state in bits `[7:4]`, `0 = HS`).
pub const DLPL_TX_SLSM_STATUS_TX: u32 = 0x2024;
/// `NV_PNVL_SL1_SLSM_STATUS_RX` (`_nv038094rm`: primary state in bits `[7:4]`, `0 = HS`).
pub const DLPL_RX_SLSM_STATUS_RX: u32 = 0x3014;
pub const DLPL_RXCAL_CTRL: u32 = 0x281c;
pub const DLPL_RXCAL_STATUS: u32 = 0x2838;

/// Decoded `DLPL_SUBLINK_CHANGE` status (`bits [1:0]`, `_nv038539rm`).
pub const SUBLINK_CHANGE_STATUS_DONE: u32 = 0;
pub const SUBLINK_CHANGE_STATUS_BUSY: u32 = 1;
pub const SUBLINK_CHANGE_STATUS_FAULT: u32 = 2;
pub const SUBLINK_CHANGE_STATUS_ABORT: u32 = 3;

/// Decoded `DLPL_TX/RX_SLSM_STATUS` primary state (`(val >> 4) & 0xf`, `_nv038130rm`/`_nv038094rm`).
pub const SUBLINK_STATE_HS: u8 = 0x00;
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
    crate::le::idx::u32(buf, byte_off)
}

/// Board-specific masks for the two GV100 NVLink reporting controls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gv100NvlinkCaps {
    pub discovered: u8,
    pub enabled: u8,
    pub bridge_sensable: u8,
    pub bridged: u8,
}

/// First PTOP IOCTRL address, with type before address (`_nv047218rm`, `0x7ddb69`).
fn first_ioctrl_base(read: &mut impl FnMut(u32) -> Option<u32>) -> Option<u32> {
    let mut base = None;
    for index in 0..64 {
        let word = read(super::legacy_hal::mmu_v1::NV_PTOP_DEVICE_INFO_BASE + 4 * index)?;
        let chain = word >> 31 != 0;
        match (word & 3, &mut base) {
            (3, slot) => *slot = (chain && ((word >> 2) & 0x1fff_ffff) == 0x12).then_some(0),
            (tag @ (1 | 2), Some(base)) => {
                if tag == 1 {
                    *base = word & 0x00ff_f000;
                }
                if !chain {
                    return (*base != 0).then_some(*base);
                }
            }
            _ => {}
        }
    }
    None
}

/// Reads GV100 IOCTRL link instances before board filtering (`_nv047224rm`, `0x7e81a0`).
pub fn gv100_ioctrl_link_mask(mut read: impl FnMut(u32) -> Option<u32>) -> Option<u8> {
    let base = first_ioctrl_base(&mut read)?;
    // Reading the HBM multicast window can hang the PRI ring.
    if super::hbm_clock::is_forbidden_read(base) || (read(base)? >> 2) & 0x3f != 1 {
        return None;
    }
    let count = (read(base + 4)? >> 24) & 0x3f;
    let mut link = None;
    let mut mask = 0;
    for index in 0..count {
        let word = read(base + 4 * index)?;
        let chain = word >> 31 != 0;
        match word & 3 {
            1 if !chain => return None,
            1 => {
                let instance = ((word >> 8) & 0xff) as usize;
                // GP100 counts type 3. The GV100 HAL counts type 11.
                link =
                    (((word >> 2) & 0x3f) == 11 && instance < GV100_MAX_LINKS).then_some(instance);
            }
            2 | 3 if !chain => {
                if let Some(instance) = link.take() {
                    mask |= 1u8 << instance;
                }
            }
            _ => {}
        }
    }
    Some(mask)
}

/// Returns `true` if GV100 NVLink IOCTRL (`0x00a0_0000`) is present and out of reset.
pub fn has_nvlink_ioctrl<R: RegisterIo>(regs: &mut R) -> bool {
    let disc0 = rd(regs, IOCTRL_BASE);
    disc0 != 0 && disc0 != 0xffff_ffff && (disc0 & 0xffff_0000) != 0xbadf_0000
}

/// Reads the current DLPL link state (`0=INIT, 1=HWCFG, 2=SWCFG/SAFE, 3=ACTIVE`).
pub fn link_state<R: RegisterIo>(regs: &mut R, link: u8) -> u8 {
    if usize::from(link) >= GV100_MAX_LINKS {
        return 0xff;
    }
    (rd(regs, dlpl_base(link) + DLPL_LINK_STATE) & 0xff) as u8
}

/// Starts a non-blocking TX/RX sublink transition to `SAFE` (`_nv038539rm` `0x7e0ff9`:
/// `DLPL+0x44 = (rd & 0xffff_0f03) | 0x64`, preserving hardware status bits `[1:0]`).
/// Both ends must issue this before polling.
pub fn start_sublink_safe<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let reg = dlpl_base(link) + DLPL_SUBLINK_CHANGE;
    let cur = rd(regs, reg);
    wr(regs, reg, (cur & 0xffff_0f03) | 0x0000_0064);
}

/// Starts a non-blocking TX/RX sublink transition from `SAFE` to `HS` (`_nv038539rm` `0x7e1250`:
/// `DLPL+0x44 = (rd & 0xffff_0f03) | 0x04`, preserving hardware status bits `[1:0]`).
/// Both ends must issue this before polling.
pub fn start_sublink_hs<R: RegisterIo>(regs: &mut R, link: u8) {
    if usize::from(link) >= GV100_MAX_LINKS {
        return;
    }
    let reg = dlpl_base(link) + DLPL_SUBLINK_CHANGE;
    let cur = rd(regs, reg);
    wr(regs, reg, (cur & 0xffff_0f03) | 0x0000_0004);
}

/// Reads `DLPL + 0x44` (`SUBLINK_CHANGE`) status (`0=DONE, 1=BUSY, 2=FAULT, 3=ABORT`).
pub fn sublink_change_status<R: RegisterIo>(regs: &mut R, link: u8) -> u32 {
    if usize::from(link) >= GV100_MAX_LINKS {
        return 0;
    }
    rd(regs, dlpl_base(link) + DLPL_SUBLINK_CHANGE)
}

/// Reads TX SLSM primary state (`(DLPL + 0x2024 >> 4) & 0xf`, `0 = HS`, `_nv038130rm`).
pub fn tx_sublink_primary_state<R: RegisterIo>(regs: &mut R, link: u8) -> u8 {
    if usize::from(link) >= GV100_MAX_LINKS {
        return 0xff;
    }
    ((rd(regs, dlpl_base(link) + DLPL_TX_SLSM_STATUS_TX) >> 4) & 0xf) as u8
}

/// Reads RX SLSM primary state (`(DLPL + 0x3014 >> 4) & 0xf`, `0 = HS`, `_nv038094rm`).
pub fn rx_sublink_primary_state<R: RegisterIo>(regs: &mut R, link: u8) -> u8 {
    if usize::from(link) >= GV100_MAX_LINKS {
        return 0xff;
    }
    ((rd(regs, dlpl_base(link) + DLPL_RX_SLSM_STATUS_RX) >> 4) & 0xf) as u8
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

/// Decoded completion status for a MINION DLCMD register (`0x00a0_6900 + link * 4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DlcmdStatus {
    Busy,
    Ok,
    Fault(u32),
}

/// Reads the raw `MINION_DL_CMD(link)` register.
pub fn dlcmd_raw<R: RegisterIo>(regs: &mut R, link: u8) -> u32 {
    if usize::from(link) >= GV100_MAX_LINKS {
        return 0;
    }
    rd(regs, MINION_DL_CMD_BASE + (link as u32) * 4)
}

/// Polls `MINION_DL_CMD(link)` checking BOTH `READY` (bit 31) and `FAULT` (bit 30).
pub fn dlcmd_poll<R: RegisterIo>(regs: &mut R, link: u8) -> DlcmdStatus {
    if usize::from(link) >= GV100_MAX_LINKS {
        return DlcmdStatus::Ok;
    }
    let v = dlcmd_raw(regs, link);
    if (v & DL_CMD_READY) == 0 {
        DlcmdStatus::Busy
    } else if (v & DL_CMD_FAULT) != 0 {
        DlcmdStatus::Fault(v)
    } else {
        DlcmdStatus::Ok
    }
}

/// Sends one MINION DLCMD to `link` and waits for `READY`, returning `Err(raw_reg)` on
/// `DL_CMD_FAULT` (bit 30) or timeout (`_nv038318rm`, `_nv038230rm`).
pub fn send_dlcmd_checked<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link: u8,
    cmd: u32,
    mut delay_us: D,
) -> Result<(), u32> {
    if usize::from(link) >= GV100_MAX_LINKS {
        return Err(0xffff_ffff);
    }
    let reg = MINION_DL_CMD_BASE + (link as u32) * 4;
    // Wait for prior command to complete (bit 31 = READY).
    let mut ready = false;
    let mut last = 0u32;
    for _ in 0..5000u32 {
        last = rd(regs, reg);
        if (last & DL_CMD_READY) != 0 {
            ready = true;
            break;
        }
        delay_us(10);
    }
    if !ready {
        return Err(last);
    }
    // Issue command (bit 30 clears any prior fault bit, low byte is opcode).
    wr(regs, reg, (cmd & 0xff) | DL_CMD_FAULT);
    // Poll until READY is set again.
    for _ in 0..10_000u32 {
        let v = rd(regs, reg);
        if (v & DL_CMD_READY) != 0 {
            return if (v & DL_CMD_FAULT) == 0 {
                Ok(())
            } else {
                Err(v)
            };
        }
        last = v;
        delay_us(10);
    }
    Err(last)
}

/// Sends one MINION DLCMD to `link` and waits for `READY` (`_nv038318rm`, `_nv038230rm`).
pub fn send_dlcmd<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link: u8,
    cmd: u32,
    delay_us: D,
) -> bool {
    send_dlcmd_checked(regs, link, cmd, delay_us).is_ok()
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
    // Unfreeze GV100 DLPL RX flit/lane CRC error counters (`_nv037954rm`:
    // `DLPL+0x3280` bits `[9:8]` = `0x300` freeze; clearing enables counting).
    let d3280 = rd(regs, dlpl + 0x3280);
    wr(regs, dlpl + 0x3280, d3280 & !0x0000_0300);
}

/// Writes `desired` to `offset`, skipping the MMIO write when `skip_if_unchanged` is set
/// and the register already reads back `desired`.
#[inline]
fn write_reg_if_needed<R: RegisterIo>(
    regs: &mut R,
    offset: u32,
    cur: u32,
    desired: u32,
    skip_if_unchanged: bool,
) {
    if !(skip_if_unchanged && cur == desired) {
        wr(regs, offset, desired);
    }
}

fn enable_ioctrl_pll_clk_checked<R: RegisterIo>(regs: &mut R, skip_if_unchanged: bool) {
    let cur = rd(regs, IOCTRL_PLL_CLK_EN);
    write_reg_if_needed(regs, IOCTRL_PLL_CLK_EN, cur, cur | 0x40, skip_if_unchanged);
}

/// Enables IOCTRL PLL clock output (`_nv037939rm`: `IOCTRL+0x800 |= 0x40`), called by
/// `_nv038279rm` between `INITPLL` (0x21) and `TXCLKSWITCH_PLL` (0x14).
pub fn enable_ioctrl_pll_clk<R: RegisterIo>(regs: &mut R) {
    enable_ioctrl_pll_clk_checked(regs, false);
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

#[must_use]
fn enable_nvlink_refclk_mask_checked<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link_mask: u8,
    skip_if_unchanged: bool,
    mut delay_us: D,
) -> u8 {
    let mask = link_mask & 0x3f;
    if mask == 0 {
        return 0;
    }
    let ctrl = rd(regs, PTRIM_SYS_NVLINK_PLL_CTRL);
    write_reg_if_needed(
        regs,
        PTRIM_SYS_NVLINK_PLL_CTRL,
        ctrl,
        ctrl | 0x0000_1000,
        skip_if_unchanged,
    );

    let refclk = rd(regs, PTOP_NVLINK_REFCLK_CFG);
    write_reg_if_needed(
        regs,
        PTOP_NVLINK_REFCLK_CFG,
        refclk,
        (refclk & 0xffff_c3f8) | 0x0000_1c17,
        skip_if_unchanged,
    );

    for link in 0..(GV100_MAX_LINKS as u32) {
        if (mask & (1u8 << link)) != 0 {
            let reg = PTRIM_SYS_NVLINK_LINK_CLK_BASE + link * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE;
            let cur = rd(regs, reg);
            wr(regs, reg, cur & !1u32);
        }
    }

    let mut pending = mask;
    for _ in 0..300u32 {
        for link in 0..(GV100_MAX_LINKS as u32) {
            let bit = 1u8 << link;
            if (pending & bit) != 0 {
                let sts_reg =
                    PTRIM_SYS_NVLINK_LINK_CLK_BASE + link * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE + 4;
                if (rd(regs, sts_reg) & 0x20) == 0 {
                    pending &= !bit;
                }
            }
        }
        if pending == 0 {
            return 0;
        }
        delay_us(100);
    }
    pending
}

/// Enables GV100 NVLink PLL reference clocks (`_nv021147rm` / `clkNvlinkInitPll_GV100`)
/// scoped strictly to links in `link_mask` (bits `0..6`):
/// 1. `0x132410 |= 0x1000`
/// 2. `0x022424 = (rd & 0xffff_c3f8) | 0x1c17` (enables master PLL refclks 0, 2, 4)
/// 3. For each link in `link_mask`: `0x132420 + link*0x10 &= !1`
/// 4. Poll `(rd(0x132424 + link*0x10) & 0x20) == 0` for links in `link_mask` (up to 30 ms).
///
/// Returns the bitmask of links in `link_mask` whose busy bit 5 remained set after timeout
/// (`0` means every requested link switched cleanly).
#[must_use]
pub fn enable_nvlink_refclk_mask<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    link_mask: u8,
    delay_us: D,
) -> u8 {
    enable_nvlink_refclk_mask_checked(regs, link_mask, false, delay_us)
}

/// Enables GV100 NVLink PLL reference clocks across all 6 links, returning `true` when every
/// link clears busy bit 5 before the 30 ms timeout.
#[must_use]
pub fn enable_nvlink_refclk<R: RegisterIo, D: FnMut(u32)>(regs: &mut R, delay_us: D) -> bool {
    enable_nvlink_refclk_mask(regs, 0x3f, delay_us) == 0
}

/// Training warning stage codes reported via the caller's diagnostic callback.
pub const STAGE_INITRXTERM: u32 = 1;
pub const STAGE_INITPLL: u32 = 2;
pub const STAGE_REFCLK: u32 = 3;
pub const STAGE_INITPHY: u32 = 5;
pub const STAGE_RXCAL: u32 = 6;
pub const STAGE_INITLANEENABLE: u32 = 7;
pub const STAGE_INITDLPL: u32 = 8;
pub const STAGE_SUBLINK_HS: u32 = 13;
pub const STAGE_ACTIVE_TIMEOUT: u32 = 14;
pub const STAGE_SUBLINK_VERIFY: u32 = 15;
/// Emitted once when a persistently failing link exhausts its bounded cross-probe retry
/// allowance and is quarantined until link success, GPU reset/reactivation, or module reload.
pub const STAGE_LINK_QUARANTINED: u32 = 16;

/// Maximum number of GPUs tracked simultaneously in [`train_gv100_nvlink_devices`].
pub const MAX_NVL_TRAIN_ENGINES: usize = 16;

/// Per-GPU NVLink training state exposed by a live engine or host test mock.
///
/// Cross-probe failure tracking (`fail_once_mask` / `exhausted_mask`) bounds retries to two
/// failed probes (initial attempt + one retry) for:
/// - local-only Stage 1a failures (`INITRXTERM`, `INITPLL`, `REFCLK`, `INITPHY`), which reset
///   only on link training success (`ACTIVE`), module reload, or that GPU's own reset/reactivation;
/// - known-peer Stage 1b/1c failures (`last_peer_gpu != 0`: `RXCAL`, `INITLANEENABLE`,
///   `INITDLPL`), which are counted only on the failing endpoint (the unfailed peer is not
///   quarantined and continues sending AN0 on later probes until either endpoint resets); and
/// - Stages 4–6 failures (`SUBLINK_HS`, `ACTIVE_TIMEOUT`, `SUBLINK_VERIFY`) on a reciprocally
///   confirmed pair dropped by `record_and_drop_failed_pairs`, where both endpoints of the
///   dropped pair are counted once per probe and, if either endpoint reaches quarantine during
///   that drop, the reciprocal peer is quarantined together (at most one quarantine warning per
///   endpoint; each endpoint logs its own failing stage, copying the failing side's stage only
///   when the peer itself did not fail).
///
/// Once `last_peer_gpu != 0`, resetting or deactivating either endpoint clears all
/// failure/quarantine counts on that link for both endpoints (including any earlier single
/// local-stage failure): [`clear_peer_link_failures`] preserves cached Stage 1a init masks
/// (`pll_init_mask`, `refclk_init_mask`, `phy_init_mask`, `tlc_init_mask`) on the surviving
/// peer, while the reset or in-place reactivated GPU's `LiveEngine::clear_nvlink_state` clears
/// all of its NVLink state including those masks.
///
/// Retries that are not counted toward quarantine (and still retry on later GPU probes):
/// - peer-influenced Stage 1b/1c failures (`RXCAL`, `INITLANEENABLE`, `INITDLPL`) whose peer has
///   never been reciprocally discovered (`last_peer_gpu == 0`),
/// - links still waiting in `HWCFG` or without reciprocal AN0 tokens, and
/// - any link for which a SAFE request (`INIT -> SAFE` or `ACTIVE -> SAFE`) was issued and
///   which does not reach `SWCFG` within the 100-poll (~100 ms shared) wait window (including
///   links starting in `INIT` that remain in `INIT`, which may also re-run Stage 1b/1c on the
///   next probe).
pub trait NvlinkTrainDevice: RegisterIo {
    fn is_nvlink_ready(&self) -> bool;
    fn gpu_id(&self) -> u32;
    fn pll_init_mask(&self) -> u8;
    fn set_pll_init_mask(&mut self, mask: u8);
    fn refclk_init_mask(&self) -> u8;
    fn set_refclk_init_mask(&mut self, mask: u8);
    fn phy_init_mask(&self) -> u8;
    fn set_phy_init_mask(&mut self, mask: u8);
    fn tlc_init_mask(&self) -> u8;
    fn set_tlc_init_mask(&mut self, mask: u8);
    fn fail_once_mask(&self) -> u8;
    fn set_fail_once_mask(&mut self, mask: u8);
    fn exhausted_mask(&self) -> u8;
    fn set_exhausted_mask(&mut self, mask: u8);
    fn last_peer_gpu(&self, link: u8) -> u32;
    fn set_last_peer_gpu(&mut self, link: u8, peer_gpu_id: u32);
    fn links(&self) -> &[crate::gpu::nvlink::NvlinkLiveLinkInfo; GV100_MAX_LINKS];
    fn links_mut(&mut self) -> &mut [crate::gpu::nvlink::NvlinkLiveLinkInfo; GV100_MAX_LINKS];
}

/// Clears active peer links and per-link failure/quarantine masks on surviving devices for
/// links associated with `reset_gpu_id` — including dropped pairs remembered via
/// `last_peer_gpu` after `record_and_drop_failed_pairs` zeroed `remote_gpu_id`. Cached Stage 1a
/// init masks on surviving peers are preserved, while the reset or in-place reactivated GPU's
/// own NVLink state is cleared by `LiveEngine::clear_nvlink_state`. Local-only failures
/// (`last_peer_gpu == 0`) remain quarantined until their own GPU resets; links known to face a
/// different GPU (`last_peer_gpu != 0 && != reset_gpu_id`) are left untouched here and clear
/// when either their own GPU or that peer GPU resets.
pub fn clear_peer_link_failures<D: NvlinkTrainDevice>(devices: &mut [D], reset_gpu_id: u32) {
    if reset_gpu_id == 0 {
        return;
    }
    let n = devices.len().min(MAX_NVL_TRAIN_ENGINES);
    for dev in devices.iter_mut().take(n) {
        let gid = dev.gpu_id();
        if gid == 0 || gid == reset_gpu_id {
            continue;
        }
        let mut clear_mask = 0u8;
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            let slot = &mut dev.links_mut()[usize::from(link)];
            let active_to_reset = slot.remote_gpu_id == reset_gpu_id;
            if active_to_reset {
                slot.active = false;
                slot.remote_gpu_id = 0;
                slot.remote_link = 0;
            }
            let last_peer = dev.last_peer_gpu(link);
            if active_to_reset || last_peer == reset_gpu_id {
                clear_mask |= bit;
                dev.set_last_peer_gpu(link, 0);
            }
        }
        if clear_mask != 0 {
            dev.set_fail_once_mask(dev.fail_once_mask() & !clear_mask);
            dev.set_exhausted_mask(dev.exhausted_mask() & !clear_mask);
        }
    }
}

/// Returns `true` for Stage 1b/1c steps that are re-run on each probe and can fail while a
/// remote peer GPU has not yet probed (`RXCAL`, `INITLANEENABLE`, `INITDLPL`).
#[inline]
fn is_peer_influenced_stage(stage: u8) -> bool {
    matches!(
        u32::from(stage),
        STAGE_RXCAL | STAGE_INITLANEENABLE | STAGE_INITDLPL
    )
}

/// Marks `quarantine_mask` bits in `exhausted_mask` and emits one [`STAGE_LINK_QUARANTINED`]
/// warning per newly quarantined link using the supplied per-link stage array.
fn quarantine_links<D, W>(
    dev: &mut D,
    quarantine_mask: u8,
    fail_stages: &[u8; GV100_MAX_LINKS],
    warn: &mut W,
) where
    D: NvlinkTrainDevice,
    W: FnMut(u32, u32, u32, u32),
{
    let prev_exhausted = dev.exhausted_mask();
    let newly_exhausted = (quarantine_mask & GV100_LINK_MASK) & !prev_exhausted;
    if newly_exhausted == 0 {
        return;
    }
    dev.set_exhausted_mask(prev_exhausted | newly_exhausted);
    let gid = dev.gpu_id();
    for link in 0..(GV100_MAX_LINKS as u8) {
        if (newly_exhausted & (1u8 << link)) != 0 {
            warn(
                gid,
                u32::from(link),
                STAGE_LINK_QUARANTINED,
                u32::from(fail_stages[usize::from(link)]),
            );
        }
    }
}

/// Records per-link training failures for a single probe. A first failure sets
/// `fail_once_mask` (permitting one retry on a subsequent probe); a second failure sets
/// `exhausted_mask` and logs [`STAGE_LINK_QUARANTINED`] with the GPU ID, link ID, and last
/// failing stage so persistently wedged links do not re-enter serial timeouts on later probes.
fn record_link_failures<D, W>(
    dev: &mut D,
    failed_mask: u8,
    fail_stages: &[u8; GV100_MAX_LINKS],
    warn: &mut W,
) where
    D: NvlinkTrainDevice,
    W: FnMut(u32, u32, u32, u32),
{
    let failed = failed_mask & GV100_LINK_MASK;
    if failed == 0 {
        return;
    }
    let prev_once = dev.fail_once_mask();
    quarantine_links(dev, prev_once & failed, fail_stages, warn);
    dev.set_fail_once_mask(prev_once | failed);
}

/// Symmetrically accounts failures to both endpoints of every failed reciprocal pair
/// (at most once per link per probe; each endpoint keeps its own failing stage, copying the
/// failing side's stage only when the peer itself did not fail, before clearing link
/// metadata). If either endpoint reaches quarantine during this pair drop, the reciprocal peer
/// is quarantined together directly via [`quarantine_links`] (without counting the failure a
/// second time, emitting at most one quarantine warning per endpoint with that same
/// per-endpoint stage), and both endpoints are dropped from `cand` so HSHUB never receives
/// asymmetric peer masks and neither side continues retrying alone.
#[inline(never)]
fn record_and_drop_failed_pairs<D, W>(
    devices: &mut [D],
    cand: &mut [u8; MAX_NVL_TRAIN_ENGINES],
    failed: &[u8; MAX_NVL_TRAIN_ENGINES],
    mut stages: Option<&mut [[u8; GV100_MAX_LINKS]; MAX_NVL_TRAIN_ENGINES]>,
    fallback_stage: u8,
    warn: &mut W,
) where
    D: NvlinkTrainDevice,
    W: FnMut(u32, u32, u32, u32),
{
    let n = devices.len().min(MAX_NVL_TRAIN_ENGINES);
    let mut peer_drops = [0u8; MAX_NVL_TRAIN_ENGINES];
    for ei in 0..n {
        if failed[ei] == 0 {
            continue;
        }
        let local_gid = devices[ei].gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            if (failed[ei] & (1u8 << link)) == 0 {
                continue;
            }
            let info = devices[ei].links()[usize::from(link)];
            if info.remote_gpu_id != 0 && usize::from(info.remote_link) < GV100_MAX_LINKS {
                let rlink = usize::from(info.remote_link);
                let rbit = 1u8 << info.remote_link;
                for pj in 0..n {
                    if devices[pj].is_nvlink_ready() && devices[pj].gpu_id() == info.remote_gpu_id {
                        let pinfo = devices[pj].links()[rlink];
                        if !pinfo.active
                            && pinfo.remote_gpu_id == local_gid
                            && pinfo.remote_link == link
                        {
                            peer_drops[pj] |= rbit;
                            if (failed[pj] & rbit) == 0 {
                                if let Some(ref mut st) = stages {
                                    st[pj][rlink] = st[ei][usize::from(link)];
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let uniform_stages = [fallback_stage; GV100_MAX_LINKS];
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        let drop_m = failed[ei] | peer_drops[ei];
        if drop_m == 0 {
            continue;
        }
        let dev_stages = match stages {
            Some(ref st) => &st[ei],
            None => &uniform_stages,
        };
        record_link_failures(dev, drop_m, dev_stages, &mut *warn);
    }
    let mut peer_quarantine = [0u8; MAX_NVL_TRAIN_ENGINES];
    for ei in 0..n {
        let drop_m = failed[ei] | peer_drops[ei];
        let ex_drop = drop_m & devices[ei].exhausted_mask();
        if ex_drop == 0 {
            continue;
        }
        let local_gid = devices[ei].gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            if (ex_drop & (1u8 << link)) == 0 {
                continue;
            }
            let info = devices[ei].links()[usize::from(link)];
            if info.remote_gpu_id != 0 && usize::from(info.remote_link) < GV100_MAX_LINKS {
                let rlink = usize::from(info.remote_link);
                let rbit = 1u8 << info.remote_link;
                for pj in 0..n {
                    if devices[pj].is_nvlink_ready()
                        && devices[pj].gpu_id() == info.remote_gpu_id
                        && ((failed[pj] | peer_drops[pj]) & rbit) != 0
                        && (devices[pj].exhausted_mask() & rbit) == 0
                    {
                        let pinfo = devices[pj].links()[rlink];
                        if !pinfo.active
                            && pinfo.remote_gpu_id == local_gid
                            && pinfo.remote_link == link
                        {
                            peer_quarantine[pj] |= rbit;
                        }
                    }
                }
            }
        }
    }
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        let drop_m = failed[ei] | peer_drops[ei];
        if drop_m == 0 {
            continue;
        }
        if peer_quarantine[ei] != 0 {
            let dev_stages = match stages {
                Some(ref st) => &st[ei],
                None => &uniform_stages,
            };
            quarantine_links(dev, peer_quarantine[ei], dev_stages, &mut *warn);
        }
        cand[ei] &= !drop_m;
        for link in 0..(GV100_MAX_LINKS as u8) {
            if (drop_m & (1u8 << link)) != 0 {
                let slot = &mut dev.links_mut()[usize::from(link)];
                slot.active = false;
                slot.remote_gpu_id = 0;
                slot.remote_link = 0;
            }
        }
    }
}

/// Stage 1 (`INITRXTERM -> INITPLL + refclk -> INITPHY -> RXCAL -> INITLANEENABLE -> INITDLPL
/// -> init_tlc/init_mif -> SWCFG/SAFE`) across all ready GV100 devices.
///
/// Any link that fails an early stage is recorded in `init_failed` and excluded from all
/// subsequent stages (`INITPHY`, `TLC`, `SAFE`, and discovery). Shared PLL initialization
/// (`pll_init_mask`) is tracked separately from per-link refclk completion (`refclk_init_mask`),
/// so a slave link whose refclk timed out (or whose master was already in `SWCFG`/`ACTIVE`)
/// retries only its own refclk on subsequent probes without re-issuing `INITPLL`, and no link
/// without `refclk_init_mask` set may advance to `INITPHY` or later stages.
#[inline(never)]
fn init_gv100_links_to_safe<D, F, W>(
    devices: &mut [D],
    delay_us: &mut F,
    warn: &mut W,
) -> [u8; MAX_NVL_TRAIN_ENGINES]
where
    D: NvlinkTrainDevice,
    F: FnMut(u32),
    W: FnMut(u32, u32, u32, u32),
{
    let n = devices.len().min(MAX_NVL_TRAIN_ENGINES);
    let mut exhausted = [0u8; MAX_NVL_TRAIN_ENGINES];
    let mut init_failed = [0u8; MAX_NVL_TRAIN_ENGINES];
    let mut fail_stage = [[0u8; GV100_MAX_LINKS]; MAX_NVL_TRAIN_ENGINES];
    for (ei, dev) in devices.iter().take(n).enumerate() {
        if dev.is_nvlink_ready() {
            let ex = dev.exhausted_mask() & GV100_LINK_MASK;
            exhausted[ei] = ex;
            init_failed[ei] = ex;
        }
    }

    // 1a. Per-link INITRXTERM + PLL master INITPLL + PTRIM refclk switch.
    //     NOTE: Stock 580.178.04 `_nv005900rm` binds GV100 (bit 3) slot `0x728` to
    //     `_nv038543rm` (`enable_nvlink_refclk`), NOT `_nv038544rm` (`DLCMD 0x14`,
    //     TU102/TU104 only); GV100 MINION ucode returns `0xc000_0014` (`FAULT`) on `0x14`.
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if !dev.is_nvlink_ready() {
            continue;
        }
        let gid = dev.gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (dev.phy_init_mask() & bit) != 0 || (init_failed[ei] & bit) != 0 {
                continue;
            }
            if link_state(dev, link) == LINK_STATE_INIT {
                if let Err(raw) = send_dlcmd_checked(dev, link, DLCMD_INITRXTERM, &mut *delay_us) {
                    warn(gid, u32::from(link), STAGE_INITRXTERM, raw);
                    init_failed[ei] |= bit;
                    fail_stage[ei][usize::from(link)] = STAGE_INITRXTERM as u8;
                }
            }
        }

        let mut pll_pending = 0u8;
        let mut refclk_step_mask = 0u8;
        let mut has_active_link = false;
        for &master in &GV100_PLL_MASTER_LINKS {
            let mbit = 1u8 << master;
            let slave = master + 1;
            let sbit = 1u8 << slave;
            let pair_bits = mbit | sbit;
            let st_m = link_state(dev, master);
            let st_s = link_state(dev, slave);
            if dev.links()[usize::from(master)].active
                || dev.links()[usize::from(slave)].active
                || st_m == LINK_STATE_ACTIVE
                || st_s == LINK_STATE_ACTIVE
            {
                has_active_link = true;
            }
            let m_clocked = st_m == LINK_STATE_SWCFG || st_m == LINK_STATE_ACTIVE;
            let s_clocked = st_s == LINK_STATE_SWCFG || st_s == LINK_STATE_ACTIVE;

            // Reloaded links already in hardware SWCFG/ACTIVE already have a live refclk.
            let mut hw_refclk = 0u8;
            if m_clocked {
                hw_refclk |= mbit;
            }
            if s_clocked {
                hw_refclk |= sbit;
            }
            if hw_refclk != 0 {
                dev.set_refclk_init_mask(dev.refclk_init_mask() | hw_refclk);
            }

            if (dev.pll_init_mask() & mbit) == 0 {
                if !(m_clocked || s_clocked) {
                    if (init_failed[ei] & pair_bits) == pair_bits || (exhausted[ei] & mbit) != 0 {
                        continue;
                    }
                    match send_dlcmd_checked(dev, master, DLCMD_INITPLL, &mut *delay_us) {
                        Ok(()) => {
                            pll_pending |= mbit;
                            refclk_step_mask |= mbit | (sbit & !init_failed[ei]);
                        }
                        Err(raw) => {
                            warn(gid, u32::from(master), STAGE_INITPLL, raw);
                            init_failed[ei] |= pair_bits;
                            fail_stage[ei][usize::from(master)] = STAGE_INITPLL as u8;
                            fail_stage[ei][usize::from(slave)] = STAGE_INITPLL as u8;
                        }
                    }
                    continue;
                }
                // At least one link on this shared PLL is already in hardware SWCFG/ACTIVE:
                // mark the shared PLL initialized without re-issuing INITPLL, then fall
                // through so an unclocked sibling still switches its own refclk.
                dev.set_pll_init_mask(dev.pll_init_mask() | mbit);
            }

            // Shared PLL is already initialized (from a prior probe or an already-clocked
            // sibling): switch refclk only for pair member(s) that have not yet succeeded.
            let need_refclk = pair_bits & !dev.refclk_init_mask() & !init_failed[ei];
            refclk_step_mask |= need_refclk;
        }
        if refclk_step_mask != 0 {
            // While any link on this GPU is already ACTIVE, avoid redundant MMIO writes to the
            // three card-wide clock/PLL registers when read-back already matches the target
            // bits; if no link is ACTIVE (initial bring-up or SAFE re-train) or any value
            // differs, write unconditionally.
            enable_ioctrl_pll_clk_checked(dev, has_active_link);
            let refclk_failed = enable_nvlink_refclk_mask_checked(
                dev,
                refclk_step_mask,
                has_active_link,
                &mut *delay_us,
            );
            for &master in &GV100_PLL_MASTER_LINKS {
                let mbit = 1u8 << master;
                let slave = master + 1;
                let sbit = 1u8 << slave;
                let pair_bits = mbit | sbit;
                let stepped = refclk_step_mask & pair_bits;
                if stepped == 0 {
                    continue;
                }
                let pair_failed = refclk_failed & stepped;
                if (pll_pending & mbit) != 0 {
                    if (pair_failed & mbit) != 0 {
                        // Shared PLL master failed refclk switch: exclude both links on this
                        // PLL pair and leave both `pll_init_mask` and `refclk_init_mask` unset
                        // so the next probe retries, while preserving other healthy PLL pairs.
                        warn(gid, u32::from(master), STAGE_REFCLK, u32::from(pair_failed));
                        init_failed[ei] |= pair_bits;
                        fail_stage[ei][usize::from(master)] = STAGE_REFCLK as u8;
                        fail_stage[ei][usize::from(slave)] = STAGE_REFCLK as u8;
                    } else {
                        dev.set_pll_init_mask(dev.pll_init_mask() | mbit);
                        dev.set_refclk_init_mask(dev.refclk_init_mask() | (stepped & !pair_failed));
                        if (pair_failed & sbit) != 0 {
                            // Master switched cleanly while only its slave link timed out on
                            // refclk: mark the shared PLL and master refclk initialized, and
                            // leave slave's `refclk_init_mask` bit clear so the next probe
                            // retries only the slave's refclk without re-issuing INITPLL.
                            warn(gid, u32::from(slave), STAGE_REFCLK, u32::from(pair_failed));
                            init_failed[ei] |= sbit;
                            fail_stage[ei][usize::from(slave)] = STAGE_REFCLK as u8;
                        }
                    }
                } else {
                    // Retrying refclk on an already-initialized shared PLL (e.g., slave retry
                    // after an earlier timeout, or sibling of an already-SWCFG/ACTIVE link).
                    dev.set_refclk_init_mask(dev.refclk_init_mask() | (stepped & !pair_failed));
                    for link in [master, slave] {
                        let bit = 1u8 << link;
                        if (pair_failed & bit) != 0 {
                            warn(gid, u32::from(link), STAGE_REFCLK, u32::from(pair_failed));
                            init_failed[ei] |= bit;
                            fail_stage[ei][usize::from(link)] = STAGE_REFCLK as u8;
                        }
                    }
                }
            }
        }
    }

    // INITPHY across links whose RXTERM/PLL/refclk succeeded.
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if !dev.is_nvlink_ready() {
            continue;
        }
        let gid = dev.gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (dev.phy_init_mask() & bit) != 0
                || (dev.refclk_init_mask() & bit) == 0
                || (init_failed[ei] & bit) != 0
            {
                continue;
            }
            if link_state(dev, link) == LINK_STATE_INIT {
                match send_dlcmd_checked(dev, link, DLCMD_INITPHY, &mut *delay_us) {
                    Ok(()) => {
                        dev.set_phy_init_mask(dev.phy_init_mask() | bit);
                    }
                    Err(raw) => {
                        warn(gid, u32::from(link), STAGE_INITPHY, raw);
                        init_failed[ei] |= bit;
                        fail_stage[ei][usize::from(link)] = STAGE_INITPHY as u8;
                    }
                }
            } else {
                dev.set_phy_init_mask(dev.phy_init_mask() | bit);
            }
        }
    }

    // 1b. Re-run RXCAL (`_nv038447rm`), INITLANEENABLE (3), and INITDLPL (4) across every
    //     non-active link with healthy refclk and PHY not yet in SWCFG/ACTIVE.
    let mut pending_safe_mask = [0u8; MAX_NVL_TRAIN_ENGINES];
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if !dev.is_nvlink_ready() {
            continue;
        }
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if dev.links()[usize::from(link)].active
                || (init_failed[ei] & bit) != 0
                || (dev.refclk_init_mask() & bit) == 0
                || (dev.phy_init_mask() & bit) == 0
            {
                continue;
            }
            let st = link_state(dev, link);
            if st != LINK_STATE_SWCFG && st != LINK_STATE_ACTIVE {
                pending_safe_mask[ei] |= bit;
                start_rxcal(dev, link);
            }
        }
    }
    if pending_safe_mask.iter().any(|&m| m != 0) {
        delay_us(200);
    }
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if pending_safe_mask[ei] == 0 {
            continue;
        }
        let gid = dev.gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (pending_safe_mask[ei] & bit) != 0 && !wait_rxcal_done(dev, link, 20, &mut *delay_us)
            {
                warn(gid, u32::from(link), STAGE_RXCAL, 0);
                pending_safe_mask[ei] &= !bit;
                init_failed[ei] |= bit;
                fail_stage[ei][usize::from(link)] = STAGE_RXCAL as u8;
            }
        }
    }

    // 1c. TX_DATA_READY (`_nv037898rm`): INITLANEENABLE (3) -> INITDLPL (4), excluding failures.
    for &(cmd, stage) in &[
        (DLCMD_INITLANEENABLE, STAGE_INITLANEENABLE),
        (DLCMD_INITDLPL, STAGE_INITDLPL),
    ] {
        for (ei, dev) in devices.iter_mut().take(n).enumerate() {
            if pending_safe_mask[ei] == 0 {
                continue;
            }
            let gid = dev.gpu_id();
            for link in 0..(GV100_MAX_LINKS as u8) {
                let bit = 1u8 << link;
                if (pending_safe_mask[ei] & bit) != 0 {
                    if let Err(raw) = send_dlcmd_checked(dev, link, cmd, &mut *delay_us) {
                        warn(gid, u32::from(link), stage, raw);
                        pending_safe_mask[ei] &= !bit;
                        init_failed[ei] |= bit;
                        fail_stage[ei][usize::from(link)] = stage as u8;
                    }
                }
            }
        }
    }

    // 1d. Per-link NVLTLC (`_nv038166rm`) + NVLMIF (`_nv038151rm`), then request SWCFG/SAFE,
    //     skipping any link that failed an earlier initialization stage.
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if !dev.is_nvlink_ready() {
            continue;
        }
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (init_failed[ei] & bit) != 0
                || (dev.refclk_init_mask() & bit) == 0
                || (dev.phy_init_mask() & bit) == 0
            {
                continue;
            }
            if (dev.tlc_init_mask() & bit) == 0 {
                init_tlc(dev, link);
                init_mif(dev, link);
                dev.set_tlc_init_mask(dev.tlc_init_mask() | bit);
            }
            if !dev.links()[usize::from(link)].active {
                let st = link_state(dev, link);
                if st == LINK_STATE_ACTIVE {
                    request_active_to_safe(dev, link);
                    pending_safe_mask[ei] |= bit;
                } else if st != LINK_STATE_SWCFG {
                    request_safe_state(dev, link);
                    pending_safe_mask[ei] |= bit;
                }
            }
        }
    }
    if pending_safe_mask.iter().any(|&m| m != 0) {
        for _ in 0..100u32 {
            let mut all_swcfg = true;
            for (ei, dev) in devices.iter_mut().take(n).enumerate() {
                if pending_safe_mask[ei] == 0 {
                    continue;
                }
                for link in 0..(GV100_MAX_LINKS as u8) {
                    if (pending_safe_mask[ei] & (1u8 << link)) != 0
                        && link_state(dev, link) != LINK_STATE_SWCFG
                    {
                        all_swcfg = false;
                    }
                }
            }
            if all_swcfg {
                break;
            }
            delay_us(1000);
        }
    }

    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if !dev.is_nvlink_ready() {
            continue;
        }
        let newly_failed = init_failed[ei] & !exhausted[ei];
        let mut countable_failed = 0u8;
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (newly_failed & bit) == 0 {
                continue;
            }
            // Peer-influenced Stage 1b/1c failures (`RXCAL`, `INITLANEENABLE`, `INITDLPL`)
            // on a link with no previously confirmed peer (`last_peer_gpu == 0`) are not
            // counted toward quarantine so a late-probing peer can still train the link.
            if is_peer_influenced_stage(fail_stage[ei][usize::from(link)])
                && dev.last_peer_gpu(link) == 0
            {
                continue;
            }
            countable_failed |= bit;
        }
        record_link_failures(dev, countable_failed, &fail_stage[ei], &mut *warn);
    }

    init_failed
}

/// Stages 2–3: Exchange AN0 discovery tokens on healthy non-active SWCFG links and admit
/// only mutually confirmed reciprocal link pairs into `cand_mask`.
#[inline(never)]
fn discover_reciprocal_an0_pairs<D, F>(
    devices: &mut [D],
    init_failed: &[u8; MAX_NVL_TRAIN_ENGINES],
    delay_us: &mut F,
) -> [u8; MAX_NVL_TRAIN_ENGINES]
where
    D: NvlinkTrainDevice,
    F: FnMut(u32),
{
    let n = devices.len().min(MAX_NVL_TRAIN_ENGINES);
    let mut wrote_any = false;
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if !dev.is_nvlink_ready() {
            continue;
        }
        let gid = dev.gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (init_failed[ei] & bit) != 0
                || (dev.refclk_init_mask() & bit) == 0
                || (dev.tlc_init_mask() & bit) == 0
            {
                continue;
            }
            if !dev.links()[usize::from(link)].active && link_state(dev, link) == LINK_STATE_SWCFG {
                let tok = make_discovery_token(gid, link);
                let _ = write_discovery_token(dev, link, tok, &mut *delay_us);
                wrote_any = true;
            }
        }
    }
    if wrote_any {
        for _ in 0..20u32 {
            delay_us(1000);
        }
    }

    let mut raw_cand_mask = [0u8; MAX_NVL_TRAIN_ENGINES];
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if !dev.is_nvlink_ready() {
            continue;
        }
        let gid = dev.gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (init_failed[ei] & bit) != 0
                || (dev.refclk_init_mask() & bit) == 0
                || (dev.tlc_init_mask() & bit) == 0
            {
                continue;
            }
            if !dev.links()[usize::from(link)].active && link_state(dev, link) == LINK_STATE_SWCFG {
                if let Some(tok) = read_discovery_token(dev, link, &mut *delay_us) {
                    if let Some((rem_gpu, rem_link)) = parse_discovery_token(tok) {
                        if rem_gpu != gid && usize::from(rem_link) < GV100_MAX_LINKS {
                            let slot = &mut dev.links_mut()[usize::from(link)];
                            slot.remote_gpu_id = rem_gpu;
                            slot.remote_link = rem_link;
                            raw_cand_mask[ei] |= bit;
                        }
                    }
                }
            }
        }
    }

    // Require reciprocal confirmation (`A -> B` AND `B -> A`) before admitting any endpoint
    // to HS training; clear any one-sided or unconfirmed discovery record immediately.
    let mut cand_mask = [0u8; MAX_NVL_TRAIN_ENGINES];
    for ei in 0..n {
        if raw_cand_mask[ei] == 0 {
            continue;
        }
        let local_gid = devices[ei].gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (raw_cand_mask[ei] & bit) == 0 {
                continue;
            }
            let info = devices[ei].links()[usize::from(link)];
            let mut reciprocal = false;
            if info.remote_gpu_id != 0 && usize::from(info.remote_link) < GV100_MAX_LINKS {
                for pj in 0..n {
                    if pj == ei || !devices[pj].is_nvlink_ready() {
                        continue;
                    }
                    if devices[pj].gpu_id() == info.remote_gpu_id {
                        let rbit = 1u8 << info.remote_link;
                        let pinfo = devices[pj].links()[usize::from(info.remote_link)];
                        if (raw_cand_mask[pj] & rbit) != 0
                            && !pinfo.active
                            && pinfo.remote_gpu_id == local_gid
                            && pinfo.remote_link == link
                        {
                            reciprocal = true;
                        }
                        break;
                    }
                }
            }
            if reciprocal {
                cand_mask[ei] |= bit;
                devices[ei].set_last_peer_gpu(link, info.remote_gpu_id);
            }
        }
    }
    for ei in 0..n {
        let drop_m = raw_cand_mask[ei] & !cand_mask[ei];
        if drop_m == 0 {
            continue;
        }
        for link in 0..(GV100_MAX_LINKS as u8) {
            if (drop_m & (1u8 << link)) != 0 {
                let slot = &mut devices[ei].links_mut()[usize::from(link)];
                slot.remote_gpu_id = 0;
                slot.remote_link = 0;
            }
        }
    }
    cand_mask
}

/// Stages 4–6: Train reciprocal candidates `SAFE -> HS -> ACTIVE`, with bounded 3x symmetric
/// HS retry restricted to confirmed reciprocal candidates and symmetric final pair drop on
/// either `ACTIVE` timeout or `TX/RX SLSM != HS`.
#[inline(never)]
fn train_reciprocal_pairs_to_active<D, F, W, L>(
    devices: &mut [D],
    cand_mask: &mut [u8; MAX_NVL_TRAIN_ENGINES],
    delay_us: &mut F,
    warn: &mut W,
    link_log: &mut L,
) where
    D: NvlinkTrainDevice,
    F: FnMut(u32),
    W: FnMut(u32, u32, u32, u32),
    L: FnMut(u32, u32, u32, u32, u32, u32),
{
    let n = devices.len().min(MAX_NVL_TRAIN_ENGINES);

    // 4a. Non-blocking sublink SAFE -> HS (0x04) with bounded 3x symmetric retry.
    //     Stock 580.178.04 `_nv005898rm` binds GV100 `ioctrlSetLinkMode` to `_nv038501rm`
    //     (not GA100+ `_nv038499rm`); GV100 MINION ucode does not implement GA100 opcodes
    //     `0x0d/0x0e/0x0f`, so proceed directly to `SUBLINK_CHANGE` SAFE -> HS (`_nv038539rm`).
    let mut hs_todo = *cand_mask;
    for attempt in 0..3u8 {
        if !hs_todo.iter().any(|&m| m != 0) {
            break;
        }
        for (ei, dev) in devices.iter_mut().take(n).enumerate() {
            if hs_todo[ei] == 0 {
                continue;
            }
            for link in 0..(GV100_MAX_LINKS as u8) {
                if (hs_todo[ei] & (1u8 << link)) != 0 {
                    start_sublink_hs(dev, link);
                }
            }
        }
        let mut hs_done = [0u8; MAX_NVL_TRAIN_ENGINES];
        let mut hs_fail = [0u8; MAX_NVL_TRAIN_ENGINES];
        for _ in 0..500u32 {
            let mut all_settled = true;
            for (ei, dev) in devices.iter_mut().take(n).enumerate() {
                if hs_todo[ei] == 0 {
                    continue;
                }
                let gid = dev.gpu_id();
                for link in 0..(GV100_MAX_LINKS as u8) {
                    let bit = 1u8 << link;
                    if (hs_todo[ei] & bit) == 0 || (hs_done[ei] & bit) != 0 {
                        continue;
                    }
                    let raw = sublink_change_status(dev, link);
                    match raw & 0x3 {
                        SUBLINK_CHANGE_STATUS_DONE => {
                            hs_done[ei] |= bit;
                        }
                        SUBLINK_CHANGE_STATUS_FAULT => {
                            hs_done[ei] |= bit;
                            hs_fail[ei] |= bit;
                            warn(gid, u32::from(link), STAGE_SUBLINK_HS, raw);
                        }
                        _ => {
                            all_settled = false;
                        }
                    }
                }
            }
            if all_settled {
                break;
            }
            delay_us(1000);
        }
        for (ei, dev) in devices.iter_mut().take(n).enumerate() {
            if hs_todo[ei] == 0 {
                continue;
            }
            let timed_out = hs_todo[ei] & !hs_done[ei];
            if timed_out != 0 {
                let gid = dev.gpu_id();
                hs_fail[ei] |= timed_out;
                for link in 0..(GV100_MAX_LINKS as u8) {
                    if (timed_out & (1u8 << link)) != 0 {
                        let raw = sublink_change_status(dev, link);
                        warn(gid, u32::from(link), STAGE_SUBLINK_HS, raw);
                    }
                }
            }
        }
        if !hs_fail.iter().any(|&m| m != 0) {
            break;
        }
        if attempt < 2 {
            // Symmetrically collect both ends of any failing pair for retry, restricted to
            // confirmed reciprocal non-active candidates in `cand_mask`.
            let mut retry_mask = [0u8; MAX_NVL_TRAIN_ENGINES];
            for ei in 0..n {
                retry_mask[ei] = hs_fail[ei] & cand_mask[ei];
            }
            for ei in 0..n {
                if hs_fail[ei] == 0 {
                    continue;
                }
                let local_gid = devices[ei].gpu_id();
                for link in 0..(GV100_MAX_LINKS as u8) {
                    if (hs_fail[ei] & (1u8 << link)) == 0 {
                        continue;
                    }
                    let info = devices[ei].links()[usize::from(link)];
                    if info.remote_gpu_id != 0 && usize::from(info.remote_link) < GV100_MAX_LINKS {
                        let rbit = 1u8 << info.remote_link;
                        for pj in 0..n {
                            if devices[pj].is_nvlink_ready()
                                && devices[pj].gpu_id() == info.remote_gpu_id
                                && (cand_mask[pj] & rbit) != 0
                            {
                                let pinfo = devices[pj].links()[usize::from(info.remote_link)];
                                if !pinfo.active
                                    && pinfo.remote_gpu_id == local_gid
                                    && pinfo.remote_link == link
                                {
                                    retry_mask[pj] |= rbit;
                                }
                            }
                        }
                    }
                }
            }
            hs_todo = retry_mask;
            for _ in 0..5u32 {
                delay_us(1000);
            }
        } else {
            record_and_drop_failed_pairs(
                devices,
                cand_mask,
                &hs_fail,
                None,
                STAGE_SUBLINK_HS as u8,
                &mut *warn,
            );
        }
    }

    if !cand_mask.iter().any(|&m| m != 0) {
        return;
    }

    // 4b. Issue NON-BLOCKING link SAFE -> ACTIVE (0xf0034) on surviving reciprocal candidates.
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if cand_mask[ei] == 0 {
            continue;
        }
        for link in 0..(GV100_MAX_LINKS as u8) {
            if (cand_mask[ei] & (1u8 << link)) != 0 {
                request_active_state(dev, link);
            }
        }
    }

    // 5. Poll up to 500 ms until surviving candidates reach ACTIVE (state == 3).
    for _ in 0..500u32 {
        let mut all_up = true;
        for (ei, dev) in devices.iter_mut().take(n).enumerate() {
            if cand_mask[ei] == 0 {
                continue;
            }
            for link in 0..(GV100_MAX_LINKS as u8) {
                if (cand_mask[ei] & (1u8 << link)) != 0
                    && link_state(dev, link) != LINK_STATE_ACTIVE
                {
                    all_up = false;
                }
            }
        }
        if all_up {
            break;
        }
        delay_us(1000);
    }

    // 6. Symmetrically validate ACTIVE + TX/RX SLSM HS across both endpoints BEFORE
    //    publishing `active = true` on either side, so HSHUB never sees asymmetric masks.
    let mut final_fail = [0u8; MAX_NVL_TRAIN_ENGINES];
    let mut final_stage = [[0u8; GV100_MAX_LINKS]; MAX_NVL_TRAIN_ENGINES];
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if cand_mask[ei] == 0 {
            continue;
        }
        let gid = dev.gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            let bit = 1u8 << link;
            if (cand_mask[ei] & bit) == 0 {
                continue;
            }
            let st = link_state(dev, link);
            let tx_sl = tx_sublink_primary_state(dev, link);
            let rx_sl = rx_sublink_primary_state(dev, link);
            if st != LINK_STATE_ACTIVE {
                warn(
                    gid,
                    u32::from(link),
                    STAGE_ACTIVE_TIMEOUT,
                    (u32::from(st) << 16) | (u32::from(tx_sl) << 8) | u32::from(rx_sl),
                );
                final_fail[ei] |= bit;
                final_stage[ei][usize::from(link)] = STAGE_ACTIVE_TIMEOUT as u8;
            } else if tx_sl != SUBLINK_STATE_HS || rx_sl != SUBLINK_STATE_HS {
                warn(
                    gid,
                    u32::from(link),
                    STAGE_SUBLINK_VERIFY,
                    (u32::from(tx_sl) << 8) | u32::from(rx_sl),
                );
                final_fail[ei] |= bit;
                final_stage[ei][usize::from(link)] = STAGE_SUBLINK_VERIFY as u8;
            }
        }
    }
    record_and_drop_failed_pairs(
        devices,
        cand_mask,
        &final_fail,
        Some(&mut final_stage),
        0,
        &mut *warn,
    );
    for (ei, dev) in devices.iter_mut().take(n).enumerate() {
        if cand_mask[ei] == 0 {
            continue;
        }
        let trained_mask = cand_mask[ei];
        dev.set_fail_once_mask(dev.fail_once_mask() & !trained_mask);
        dev.set_exhausted_mask(dev.exhausted_mask() & !trained_mask);
        let gid = dev.gpu_id();
        for link in 0..(GV100_MAX_LINKS as u8) {
            if (trained_mask & (1u8 << link)) != 0 {
                let slot = &mut dev.links_mut()[usize::from(link)];
                slot.active = true;
                let remote_gid = slot.remote_gpu_id;
                let remote_link = slot.remote_link;
                link_log(
                    gid,
                    u32::from(link),
                    remote_gid,
                    u32::from(remote_link),
                    u32::from(LINK_STATE_ACTIVE),
                    u32::from(LINK_STATE_ACTIVE),
                );
            }
        }
    }
}

/// Discovers and trains all GV100 NVLink 2.0 peer links across all currently ready GPUs.
#[inline(never)]
pub fn train_gv100_nvlink_devices<D, F, W, L>(
    devices: &mut [D],
    mut delay_us: F,
    mut warn: W,
    mut link_log: L,
) where
    D: NvlinkTrainDevice,
    F: FnMut(u32),
    W: FnMut(u32, u32, u32, u32),
    L: FnMut(u32, u32, u32, u32, u32, u32),
{
    let n = devices.len().min(MAX_NVL_TRAIN_ENGINES);
    let ready_count = devices
        .iter()
        .take(n)
        .filter(|d| d.is_nvlink_ready())
        .count();
    if ready_count < 2 {
        return;
    }
    let init_failed = init_gv100_links_to_safe(devices, &mut delay_us, &mut warn);
    let mut cand_mask = discover_reciprocal_an0_pairs(devices, &init_failed, &mut delay_us);
    if cand_mask.iter().any(|&m| m != 0) {
        train_reciprocal_pairs_to_active(
            devices,
            &mut cand_mask,
            &mut delay_us,
            &mut warn,
            &mut link_log,
        );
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

/// Exact REA-recovered direct (non-NVSwitch) `DAT_00f8f4a0` entries `0..=13` from
/// 580.178.04 `_nv039739rm` (`0x17aaf0`, `.data + 0x10c20`, stride `0xd4`):
/// - `[0]` PCIe-only (`0` NVLinks): `expose = 0x0f`, dedicated GRCEs `[0, 0]`.
/// - `[1..=4]` Sysmem-NVLink topologies (POWER9 / Witherspoon).
/// - `[5..=8]` Dual-V100 topologies: NV2 (`0x1f`), NV3 (`0x3f`), NV4 (`0x3f`), NV6 (`0x3f`).
/// - `[9..=10]` 3-GPU topologies (NV3 / asymmetric NV4).
/// - `[11..=12]` 4-GPU all-to-all NV2 mesh (`3` peers × `2` links, `expose = 0x7f`):
///   `pce2lce = [2, 3, 4, 4, 5, 5, 6, 6, 0]`, `grce = [0, SHARED | 0]` so ALL 3 peer LCEs
///   (LCE 4, 5, 6) are unshared with 2 PCEs each (saturating 48.2 / 96.4 GB/s NV2!).
/// - `[13]` 8-GPU DGX-1 cube (`4` peers × `2` links, `expose = 0xff`): uses
///   [`GV100_NVLINK_PCE2LCE`] (bonding spare PCE 8 to LCE 3) and `grce = [SHARED | 4, SHARED | 5]`.
pub const GV100_TOPO_PCIE_IDX: usize = 0;
pub const GV100_TOPO_4GPU_NV2_IDX: usize = 11;
pub const GV100_TOPO_DEFAULT_NVLINK_IDX: usize = 13;
/// The map programmed at bring-up and on a warm handoff, before NVLink training has found any
/// peer: record `[0]`. Stock `580.178.04` runs CE auto-config at init with no discovered peers
/// and writes `[0]` even on an NVLink-capable V100-SXM2 with MINION booted (BAR0 read on a
/// V100-SXM2-16GB on a PCIe adapter: `PCE2LCE = f,2,3,0,1,f,f,f,f`, `GRCE = 0,0`). Training then
/// selects the topology entry and reprograms the map with the CEs held in reset (`rmapi_engine`),
/// so a GPU without NVLink peers keeps `[0]` instead of the 8-GPU cube map.
pub const GV100_TOPO_BRINGUP_IDX: usize = GV100_TOPO_PCIE_IDX;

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

/// Selects the matching `DAT_00f8f4a0` PCE2LCE entry for the discovered NVLink topology
/// (defaulting to entry 0 PCIe-only when `nvlink_fused_off` or no peers/sysmem links).
pub fn select_gv100_pce2lce_topology(
    nvlink_fused_off: bool,
    sysmem_links: u32,
    max_links_per_peer: u32,
    num_peers: u32,
) -> &'static Gv100PceLceTopoEntry {
    if nvlink_fused_off || (sysmem_links == 0 && num_peers == 0) {
        return &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX];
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

fn write_gv100_ce_map_words<R: RegisterIo>(regs: &mut R, entry: &Gv100PceLceTopoEntry) {
    wr(regs, CE_GRCE_CONFIG_0, 0);
    wr(regs, CE_GRCE_CONFIG_1, 0);
    for (pce, &lce) in entry.pce2lce.iter().enumerate() {
        wr(regs, CE_PCE2LCE_CONFIG_BASE + (pce as u32) * 4, lce);
    }
    wr(regs, CE_GRCE_CONFIG_0, entry.grce_config[0]);
    wr(regs, CE_GRCE_CONFIG_1, entry.grce_config[1]);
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

/// Programs GV100 CE PCE2LCE / GRCE registers for the selected topology entry and returns
/// the `expose_ce_mask`.
pub fn configure_gv100_ce_pce2lce_for_topology<R: RegisterIo>(
    regs: &mut R,
    entry: &Gv100PceLceTopoEntry,
) -> u32 {
    let _ = write_gv100_ce_opt_regs_checked(regs);
    write_gv100_ce_map_words(regs, entry);
    entry.expose_ce_mask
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

/// A register word that was actually read: not all ones (a failed read, see [`rd`]) and not
/// a PRI error word (`0xbadxxxxx`).
fn valid_word(raw: u32) -> bool {
    raw != u32::MAX && (raw >> 20) != 0xbad
}

/// Returns `true` when `NV_CE_PCE2LCE_CONFIG(0..8)` and `NV_CE_GRCE_CONFIG(0..1)` already
/// hold `entry` and none of the register reads return `u32::MAX` or a PRI error (`0xbadxxxxx`).
pub fn gv100_pce2lce_matches<R: RegisterIo>(regs: &mut R, entry: &Gv100PceLceTopoEntry) -> bool {
    let pce_ok = entry.pce2lce.iter().enumerate().all(|(pce, &lce)| {
        let raw = rd(regs, CE_PCE2LCE_CONFIG_BASE + (pce as u32) * 4);
        valid_word(raw) && (raw & 0xf) == (lce & 0xf)
    });
    if !pce_ok {
        return false;
    }
    let grce_mask = CE_GRCE_SHARED | 0xf;
    let g0 = rd(regs, CE_GRCE_CONFIG_0);
    let g1 = rd(regs, CE_GRCE_CONFIG_1);
    valid_word(g0)
        && valid_word(g1)
        && (g0 & grce_mask) == (entry.grce_config[0] & grce_mask)
        && (g1 & grce_mask) == (entry.grce_config[1] & grce_mask)
}

/// GV100 `NV_PMC_BOOT_0`.
const PMC_BOOT_0_GV100: u32 = 0x1400_00a1;

/// Before the first engine reset of a bring-up: if CE0..CE8 are still disabled in
/// `NV_PMC_ENABLE` (as stock `nvidia.ko` leaves them on unload) and NVLink is present, writes
/// the bring-up PCE2LCE/GRCE map (`GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_BRINGUP_IDX]`) if a
/// different map is in place, so the CEs come out of reset already bonded. Stock leaves `[0]`
/// behind, so after a stock handoff this writes nothing.
///
/// Without NVLink (`nvlink_enabled` false, no IOCTRL, or the fuse reads as all links off,
/// including a failed read) a held map that is the 1:1 default or a stock record is left
/// alone. Any other held map is one an earlier failed step left half written; it is repaired
/// to record 0 the same way, so a retry never releases the CEs onto it.
///
/// Returns `Ok(true)` when it wrote the map and the map read back (one rewrite allowed),
/// `Ok(false)` when there was nothing to do, and `INVALID_STATE` when the map still does not
/// read back. The caller then stops the start before the engine reset, with the CEs held.
///
/// The later `reset_and_configure_gv100_ce_pce2lce` then finds the map in place. Without
/// this, a GPU handed over warm from stock (PCIe map `[f, 2, 3, 0, 1, f, f, f, f]`) can keep
/// PCE 8 out of LCE 3, and the CE3 scrubber's first memset never completes (#134).
pub fn prebond_gv100_ce_pce2lce<R: RegisterIo>(
    regs: &mut R,
    nvlink_enabled: bool,
) -> Result<bool, nv_rs_abi::NvStatus> {
    if rd(regs, 0) != PMC_BOOT_0_GV100 {
        return Ok(false);
    }
    let pmc = rd(regs, PMC_ENABLE);
    if pmc == u32::MAX || pmc & PMC_ENABLE_ALL_CE != 0 {
        return Ok(false);
    }
    let entry = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_BRINGUP_IDX];
    if gv100_pce2lce_matches(regs, entry) {
        return Ok(false);
    }
    // Without NVLink in play (nvlink=0, no IOCTRL, or a fuse that reads as all links off,
    // which includes a failed read), a held map that is the 1:1 default or a stock record is
    // left alone, as before. Anything else is a map an earlier failed step left half written:
    // it is repaired to record 0 (stock's PCIe-only record) before anything releases the CEs.
    let nvlink_present = nvlink_enabled && has_nvlink_ioctrl(regs) && !nvlink_is_fused_off(regs);
    if !nvlink_present && gv100_ce_map_is_known(regs) {
        return Ok(false);
    }
    if write_and_verify_gv100_ce_map(regs, entry) {
        Ok(true)
    } else {
        Err(crate::rmapi::status::INVALID_STATE)
    }
}

/// Writes `entry`'s PCE2LCE and GRCE words and reads them back, rewriting once if the first
/// readback does not match. Only called with CE0..CE8 held in reset. Returns whether the map
/// reads back as `entry`; on `false` the caller keeps the CEs held.
fn write_and_verify_gv100_ce_map<R: RegisterIo>(
    regs: &mut R,
    entry: &Gv100PceLceTopoEntry,
) -> bool {
    for _ in 0..2 {
        write_gv100_ce_map_words(regs, entry);
        if gv100_pce2lce_matches(regs, entry) {
            return true;
        }
    }
    false
}

/// Programs `entry` like `configure_gv100_ce_pce2lce_for_topology`. When the hardware map
/// differs, it first writes the PCE2LCE and GRCE words with CE0..CE8 held in reset through
/// `NV_PMC_ENABLE`, confirms readback while still in reset, then releases them and runs the
/// normal sequence (which also writes the per-CE prod and pipelined registers, so those land
/// on running engines).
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
    if pmc == u32::MAX {
        return Err(crate::rmapi::status::INVALID_STATE);
    }
    let needs_reprogram = !gv100_pce2lce_matches(regs, entry);
    let ce_in_reset = (pmc & PMC_ENABLE_ALL_CE) != PMC_ENABLE_ALL_CE;
    if needs_reprogram {
        regs.write32(PMC_ENABLE, pmc & !PMC_ENABLE_ALL_CE)?;
        let held = regs.read32(PMC_ENABLE)?;
        if held == u32::MAX || (held & PMC_ENABLE_ALL_CE) != 0 {
            return Err(crate::rmapi::status::INVALID_STATE);
        }
        delay_us(20);
        if !write_and_verify_gv100_ce_map(regs, entry) {
            // Keep CE0..CE8 held in reset when map readback verification fails so engines
            // never come out of reset with an unconfirmed PCE-to-LCE mapping.
            return Err(crate::rmapi::status::INVALID_STATE);
        }
    }
    if needs_reprogram || ce_in_reset {
        regs.write32(PMC_ENABLE, pmc | PMC_ENABLE_ALL_CE)?;
        let after = regs.read32(PMC_ENABLE)?;
        if after == u32::MAX || (after & PMC_ENABLE_ALL_CE) != PMC_ENABLE_ALL_CE {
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
pub fn configure_gv100_ce_pce2lce<R: RegisterIo>(regs: &mut R) {
    let _ = configure_gv100_ce_pce2lce_for_topology(
        regs,
        &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX],
    );
}

/// The 1:1 map [`restore_gv100_ce_pce2lce_default`] writes (PCE `i` on LCE `i`, no GRCE
/// shared), as an entry so [`gv100_pce2lce_matches`] can recognise it. Only the map words are
/// meaningful.
const GV100_CE_DEFAULT_MAP: Gv100PceLceTopoEntry = Gv100PceLceTopoEntry {
    sysmem_links: 0,
    max_links_per_peer: 0,
    num_peers: 0,
    symmetric: false,
    pce2lce: [0, 1, 2, 3, 4, 5, 6, 7, 8],
    grce_config: [0, 0],
    expose_ce_mask: 0,
};

/// Whether the CE map reads back as the 1:1 default or one of
/// [`GV100_PCE2LCE_TOPOLOGY_TABLE`]'s entries, rather than a mix a failed write left behind.
fn gv100_ce_map_is_known<R: RegisterIo>(regs: &mut R) -> bool {
    gv100_pce2lce_matches(regs, &GV100_CE_DEFAULT_MAP)
        || GV100_PCE2LCE_TOPOLOGY_TABLE
            .iter()
            .any(|entry| gv100_pce2lce_matches(regs, entry))
}

/// The `NV_PMC_ENABLE` value teardown writes back, given the value `saved` when the start
/// began. It is `saved`, except on a GV100 where that write would take a CE out of reset onto
/// a map nobody verified: a failed [`reset_and_configure_gv100_ce_pce2lce`] returns with
/// CE0..CE8 held and the map possibly half written. Those CE bits stay clear unless the map
/// reads back as the 1:1 default or one of [`GV100_PCE2LCE_TOPOLOGY_TABLE`]'s entries. The
/// next start then finds the CEs disabled, and prebond writes and verifies the map before
/// they run.
///
/// CEs that already run are not affected, nor is a chip whose `NV_PMC_BOOT_0` reads as a
/// valid ID of another chip. A failed read proves nothing: an unreadable `NV_PMC_BOOT_0` is
/// not another chip, and an unreadable `NV_PMC_ENABLE` does not show that no CE is held, so
/// then every CE bit of `saved` is taken as held.
pub fn gv100_ce_teardown_pmc_enable<R: RegisterIo>(regs: &mut R, saved: u32) -> u32 {
    if saved & PMC_ENABLE_ALL_CE == 0 {
        return saved;
    }
    if matches!(regs.read32(0), Ok(boot0) if valid_word(boot0) && boot0 != PMC_BOOT_0_GV100) {
        return saved;
    }
    let held = match regs.read32(PMC_ENABLE) {
        Ok(now) if valid_word(now) => saved & PMC_ENABLE_ALL_CE & !now,
        _ => saved & PMC_ENABLE_ALL_CE,
    };
    if held == 0 {
        return saved;
    }
    if gv100_ce_map_is_known(regs) {
        saved
    } else {
        saved & !held
    }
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

    /// Records PMC_ENABLE / PCE2LCE writes in order, starting from the map stock leaves.
    struct CeRegs {
        pmc: u32,
        pce2lce: [u32; 9],
        grce: [u32; 2],
        log: [(u32, u32, u32); 32],
        n: usize,
    }

    impl RegisterIo for CeRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                0 => PMC_BOOT_0_GV100,
                IOCTRL_BASE => 0x8020_0005,
                PMC_ENABLE => self.pmc,
                CE_GRCE_CONFIG_0 => self.grce[0],
                CE_GRCE_CONFIG_1 => self.grce[1],
                a if (CE_PCE2LCE_CONFIG_BASE..CE_PCE2LCE_CONFIG_BASE + 36).contains(&a) => {
                    self.pce2lce[((a - CE_PCE2LCE_CONFIG_BASE) / 4) as usize]
                }
                _ => 0,
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                PMC_ENABLE => self.pmc = value,
                CE_GRCE_CONFIG_0 => {
                    self.grce[0] = value;
                    return Ok(());
                }
                CE_GRCE_CONFIG_1 => {
                    self.grce[1] = value;
                    return Ok(());
                }
                a if (CE_PCE2LCE_CONFIG_BASE..CE_PCE2LCE_CONFIG_BASE + 36).contains(&a) => {
                    self.pce2lce[((a - CE_PCE2LCE_CONFIG_BASE) / 4) as usize] = value;
                }
                _ => return Ok(()),
            }
            self.log[self.n] = (offset, value, self.pmc);
            self.n += 1;
            Ok(())
        }
    }

    #[test]
    fn pce2lce_after_stock_handoff_is_written_with_ce_held_in_reset() {
        let mut regs = CeRegs {
            pmc: 0x1fec_dff1,
            pce2lce: GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX].pce2lce,
            grce: [0, 0],
            log: [(0, 0, 0); 32],
            n: 0,
        };
        let entry = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX];
        let mut delays = 0;
        reset_and_configure_gv100_ce_pce2lce(&mut regs, entry, |_| delays += 1).unwrap();
        assert_eq!(regs.pce2lce, GV100_NVLINK_PCE2LCE);
        assert_eq!(regs.grce, GV100_NVLINK_GRCE);
        assert_eq!(regs.pmc, 0x1fec_dff1 | PMC_ENABLE_ALL_CE);
        assert_eq!(delays, 2);
        // The full map is written ONLY while CEs are held in reset (never rewritten after release).
        let mut ce_bits = [0u32; 32];
        let mut writes = 0;
        for &(off, _, pmc) in &regs.log[..regs.n] {
            if off != PMC_ENABLE {
                ce_bits[writes] = pmc & PMC_ENABLE_ALL_CE;
                writes += 1;
            }
        }
        assert_eq!(writes, 9);
        assert_eq!(ce_bits[..9], [0; 9]);
    }

    #[test]
    fn prebond_writes_map_only_while_ce_are_disabled() {
        // Stock unloaded: CE bits clear, record [0] left behind. That is the bring-up map, so
        // there is nothing to write and the later configure skips the CE reset.
        let mut regs = CeRegs {
            pmc: 0x4200_1120,
            pce2lce: GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX].pce2lce,
            grce: [0, 0],
            log: [(0, 0, 0); 32],
            n: 0,
        };
        assert_eq!(prebond_gv100_ce_pce2lce(&mut regs, true), Ok(false));
        assert_eq!(regs.n, 0);
        regs.pmc = 0x1fec_dff1;
        let mut delays = 0;
        reset_and_configure_gv100_ce_pce2lce(
            &mut regs,
            &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_BRINGUP_IDX],
            |_| delays += 1,
        )
        .unwrap();
        assert_eq!(delays, 0);
        // CEs disabled with another map left behind (an earlier NVLink topology): write record
        // [0] while the CEs are still held, and only once.
        let mut regs = CeRegs {
            pmc: 0x4200_1120,
            pce2lce: GV100_NVLINK_PCE2LCE,
            grce: GV100_NVLINK_GRCE,
            log: [(0, 0, 0); 32],
            n: 0,
        };
        assert_eq!(prebond_gv100_ce_pce2lce(&mut regs, true), Ok(true));
        assert_eq!(
            regs.pce2lce,
            GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_PCIE_IDX].pce2lce
        );
        assert_eq!(regs.grce, [0, 0]);
        assert_eq!(regs.pmc, 0x4200_1120);
        assert_eq!(prebond_gv100_ce_pce2lce(&mut regs, true), Ok(false));
        // CEs running: never touch the map here.
        let mut regs = CeRegs {
            pmc: 0x1fec_dff1,
            pce2lce: GV100_NVLINK_PCE2LCE,
            grce: GV100_NVLINK_GRCE,
            log: [(0, 0, 0); 32],
            n: 0,
        };
        assert_eq!(prebond_gv100_ce_pce2lce(&mut regs, true), Ok(false));
        assert_eq!(regs.n, 0);
    }

    /// `CeRegs` with one register answering `value` instead, and writes to PCE 8 dropped while
    /// `drops` is not zero.
    struct Flaky {
        regs: CeRegs,
        addr: u32,
        value: Option<Result<u32, NvStatus>>,
        drops: u32,
    }

    impl RegisterIo for Flaky {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match self.value {
                Some(value) if offset == self.addr => value,
                _ => self.regs.read32(offset),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == CE_PCE2LCE_CONFIG_BASE + 8 * 4 && self.drops > 0 {
                self.drops -= 1;
                return Ok(());
            }
            self.regs.write32(offset, value)
        }
    }

    fn flaky(pmc: u32, pce2lce: [u32; 9], grce: [u32; 2], drops: u32) -> Flaky {
        Flaky {
            regs: CeRegs {
                pmc,
                pce2lce,
                grce,
                log: [(0, 0, 0); 32],
                n: 0,
            },
            addr: 0,
            value: None,
            drops,
        }
    }

    #[test]
    fn prebond_rewrites_once_then_fails_with_the_ce_held() {
        // PCE 8 drops the first write: the rewrite lands and record 0 reads back.
        let mut regs = flaky(0x4200_1120, GV100_NVLINK_PCE2LCE, GV100_NVLINK_GRCE, 1);
        assert_eq!(prebond_gv100_ce_pce2lce(&mut regs, true), Ok(true));
        assert_eq!(
            regs.regs.pce2lce,
            GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_BRINGUP_IDX].pce2lce
        );
        // PCE 8 drops both writes: prebond fails and never touches NV_PMC_ENABLE, so the CEs
        // stay held for the caller to stop before the engine reset.
        let mut regs = flaky(0x4200_1120, GV100_NVLINK_PCE2LCE, GV100_NVLINK_GRCE, 2);
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut regs, true),
            Err(crate::rmapi::status::INVALID_STATE)
        );
        assert_eq!(regs.regs.pmc, 0x4200_1120);
        assert_eq!(regs.regs.pmc & PMC_ENABLE_ALL_CE, 0);
    }

    #[test]
    fn prebond_repairs_a_half_written_map_even_without_nvlink() {
        let record0 = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_BRINGUP_IDX];
        let mut mixed = record0.pce2lce;
        mixed[8] = GV100_NVLINK_PCE2LCE[8];
        // nvlink=0, or a fuse read that fails (taken as all links off): a half-written map
        // left by an earlier failed prebond is repaired to record 0 before the engine reset.
        let mut nvlink_off = flaky(0x4200_1120, mixed, [0, 0], 0);
        let mut fuse_unreadable = flaky(0x4200_1120, mixed, [0, 0], 0);
        fuse_unreadable.addr = NV_FUSE_OPT_NVLINK_DISABLE;
        fuse_unreadable.value = Some(Err(NvStatus(0x40)));
        for (regs, nvlink) in [(&mut nvlink_off, false), (&mut fuse_unreadable, true)] {
            assert_eq!(prebond_gv100_ce_pce2lce(regs, nvlink), Ok(true));
            assert_eq!(regs.regs.pce2lce, record0.pce2lce);
            assert_eq!(regs.regs.pmc & PMC_ENABLE_ALL_CE, 0);
        }
        // And if the repair does not read back, the start still stops with the CEs held.
        let mut regs = flaky(0x4200_1120, mixed, [0, 0], 2);
        assert_eq!(
            prebond_gv100_ce_pce2lce(&mut regs, false),
            Err(crate::rmapi::status::INVALID_STATE)
        );
        // Known maps are left alone without NVLink, as before: the 1:1 default and a stock
        // record are not written.
        for (pce2lce, grce) in [
            ([0, 1, 2, 3, 4, 5, 6, 7, 8], [0, 0]),
            (GV100_NVLINK_PCE2LCE, GV100_NVLINK_GRCE),
        ] {
            let mut regs = flaky(0x4200_1120, pce2lce, grce, 0);
            assert_eq!(prebond_gv100_ce_pce2lce(&mut regs, false), Ok(false));
            assert_eq!(regs.regs.n, 0);
        }
    }

    #[test]
    fn teardown_keeps_ce_held_on_an_unverified_map() {
        let saved = 0x1fec_dff1;
        let held = 0x4200_1120;
        let record0 = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_BRINGUP_IDX];
        // A half-written map: record 0 except PCE 8, still on the cube's LCE 3.
        let mut mixed = record0.pce2lce;
        mixed[8] = GV100_NVLINK_PCE2LCE[8];
        assert_ne!(mixed, record0.pce2lce);

        let mut regs = flaky(held, mixed, [0, 0], 0);
        assert_eq!(
            gv100_ce_teardown_pmc_enable(&mut regs, saved),
            saved & !PMC_ENABLE_ALL_CE
        );
        // A map that reads back as a stock record, or as the 1:1 default: released as saved.
        let mut regs = flaky(held, record0.pce2lce, record0.grce_config, 0);
        assert_eq!(gv100_ce_teardown_pmc_enable(&mut regs, saved), saved);
        let mut regs = flaky(held, [0, 1, 2, 3, 4, 5, 6, 7, 8], [0, 0], 0);
        assert_eq!(gv100_ce_teardown_pmc_enable(&mut regs, saved), saved);
        // CEs already running, or none in `saved`: nothing to hold back.
        let mut regs = flaky(saved, mixed, [0, 0], 0);
        assert_eq!(gv100_ce_teardown_pmc_enable(&mut regs, saved), saved);
        let mut regs = flaky(held, mixed, [0, 0], 0);
        assert_eq!(gv100_ce_teardown_pmc_enable(&mut regs, held), held);
        // Another chip's valid BOOT0: not ours to judge.
        let mut regs = flaky(held, mixed, [0, 0], 0);
        regs.value = Some(Ok(0x1300_00a1));
        assert_eq!(gv100_ce_teardown_pmc_enable(&mut regs, saved), saved);
        // An unreadable BOOT0 is not another chip, and an unreadable NV_PMC_ENABLE does not
        // show the CEs running: both keep the CE bits clear on the mixed map.
        for value in [Err(NvStatus(0x40)), Ok(u32::MAX), Ok(0xbadf_1100)] {
            for addr in [0, PMC_ENABLE] {
                let mut regs = flaky(held, mixed, [0, 0], 0);
                regs.addr = addr;
                regs.value = Some(value);
                assert_eq!(
                    gv100_ce_teardown_pmc_enable(&mut regs, saved),
                    saved & !PMC_ENABLE_ALL_CE,
                    "{addr:#x} = {value:?}"
                );
            }
        }
    }

    #[test]
    fn bringup_map_is_the_stock_no_peer_map() {
        // Stock 580.178.04 on a V100-SXM2 with NVLink enabled and MINION booted, no peers:
        // 0x104034/38 = 0, 0x104040.. = f,2,3,0,1,f,f,f,f.
        let entry = &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_BRINGUP_IDX];
        assert_eq!(entry.pce2lce, [0xf, 2, 3, 0, 1, 0xf, 0xf, 0xf, 0xf]);
        assert_eq!(entry.grce_config, [0, 0]);
        // Training with no peer found keeps it; a peer moves to its topology entry.
        let none = select_gv100_pce2lce_topology(false, 0, 0, 0);
        assert_eq!(
            (none.pce2lce, none.grce_config),
            (entry.pce2lce, entry.grce_config)
        );
        let nv6 = select_gv100_pce2lce_topology(false, 0, 6, 1);
        assert_ne!(nv6.pce2lce, entry.pce2lce);
    }

    #[test]
    fn pce2lce_already_programmed_skips_ce_reset() {
        let mut regs = CeRegs {
            pmc: 0x1fec_dff1,
            pce2lce: GV100_NVLINK_PCE2LCE,
            grce: GV100_NVLINK_GRCE,
            log: [(0, 0, 0); 32],
            n: 0,
        };
        let mut delays = 0;
        reset_and_configure_gv100_ce_pce2lce(
            &mut regs,
            &GV100_PCE2LCE_TOPOLOGY_TABLE[GV100_TOPO_DEFAULT_NVLINK_IDX],
            |_| delays += 1,
        )
        .unwrap();
        assert_eq!(delays, 0);
        assert!(regs.log[..regs.n]
            .iter()
            .all(|&(off, _, _)| off != PMC_ENABLE));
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

        // Dual-V100 NV6 (1 peer x 6 links, #165) selects stock entry 8: LCE 4 backed by 5 PCEs.
        let nv6 = select_gv100_pce2lce_topology(false, 0, 6, 1);
        assert_eq!(nv6.pce2lce, [2, 3, 4, 4, 4, 4, 4, 5, 5]);
        assert_eq!(nv6.grce_config, [CE_GRCE_SHARED | 5, CE_GRCE_SHARED | 3]);
        assert_eq!(nv6.expose_ce_mask, 0x3f);
    }

    #[test]
    fn reset_and_configure_releases_retained_ce_reset_on_matching_retry() {
        struct MockRegs {
            pmc: u32,
            pce2lce: [u32; 9],
            grce: [u32; 2],
            drop_map_writes: bool,
            drop_pmc_release: bool,
        }
        impl RegisterIo for MockRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
                if offset == PMC_ENABLE {
                    Ok(self.pmc)
                } else if offset == CE_GRCE_CONFIG_0 {
                    Ok(self.grce[0])
                } else if offset == CE_GRCE_CONFIG_1 {
                    Ok(self.grce[1])
                } else if (CE_PCE2LCE_CONFIG_BASE..CE_PCE2LCE_CONFIG_BASE + 36).contains(&offset) {
                    Ok(self.pce2lce[((offset - CE_PCE2LCE_CONFIG_BASE) / 4) as usize])
                } else {
                    Ok(0)
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
                if offset == PMC_ENABLE {
                    if self.drop_pmc_release && (value & PMC_ENABLE_ALL_CE) == PMC_ENABLE_ALL_CE {
                        return Ok(());
                    }
                    self.pmc = value;
                } else if !self.drop_map_writes {
                    if offset == CE_GRCE_CONFIG_0 {
                        self.grce[0] = value;
                    } else if offset == CE_GRCE_CONFIG_1 {
                        self.grce[1] = value;
                    } else if (CE_PCE2LCE_CONFIG_BASE..CE_PCE2LCE_CONFIG_BASE + 36)
                        .contains(&offset)
                    {
                        self.pce2lce[((offset - CE_PCE2LCE_CONFIG_BASE) / 4) as usize] = value;
                    }
                }
                Ok(())
            }
        }
        let target = select_gv100_pce2lce_topology(false, 0, 2, 3);
        let mut regs = MockRegs {
            pmc: PMC_ENABLE_ALL_CE,
            pce2lce: [0, 1, 2, 3, 4, 5, 6, 7, 8],
            grce: [0, 0],
            drop_map_writes: true,
            drop_pmc_release: false,
        };
        // Attempt 1: map writes dropped -> fails verification and leaves CEs held in reset.
        assert!(reset_and_configure_gv100_ce_pce2lce(&mut regs, target, |_| {}).is_err());
        assert_eq!(regs.pmc & PMC_ENABLE_ALL_CE, 0);

        // Suppose the map now matches while CEs remain held in reset: a retry must release
        // CE reset and confirm PMC_ENABLE readback before returning Ok.
        regs.drop_map_writes = false;
        regs.pce2lce = target.pce2lce;
        regs.grce = target.grce_config;

        // If PMC_ENABLE release fails to stick, the retry must report Err.
        regs.drop_pmc_release = true;
        assert!(reset_and_configure_gv100_ce_pce2lce(&mut regs, target, |_| {}).is_err());
        assert_eq!(regs.pmc & PMC_ENABLE_ALL_CE, 0);

        // Once PMC_ENABLE release sticks, the retry releases CE reset and succeeds.
        regs.drop_pmc_release = false;
        assert_eq!(
            reset_and_configure_gv100_ce_pce2lce(&mut regs, target, |_| {}),
            Ok(target.expose_ce_mask)
        );
        assert_eq!(regs.pmc & PMC_ENABLE_ALL_CE, PMC_ENABLE_ALL_CE);
    }

    #[test]
    fn sublink_change_preserves_0xffff0f03_and_tlc_unfreezes_rx_crc() {
        struct MockTrainRegs {
            sublink: u32,
            dlcmd: [u32; GV100_MAX_LINKS],
            rx_err_ctrl: [u32; GV100_MAX_LINKS],
            refclk_busy: bool,
        }
        impl RegisterIo for MockTrainRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
                if offset == dlpl_base(1) + DLPL_SUBLINK_CHANGE {
                    return Ok(self.sublink);
                }
                for link in 0..GV100_MAX_LINKS {
                    if offset == MINION_DL_CMD_BASE + (link as u32) * 4 {
                        return Ok(self.dlcmd[link]);
                    }
                    if offset == dlpl_base(link as u8) + 0x3280 {
                        return Ok(self.rx_err_ctrl[link]);
                    }
                    if offset
                        == PTRIM_SYS_NVLINK_LINK_CLK_BASE
                            + (link as u32) * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE
                            + 4
                    {
                        return Ok(if self.refclk_busy { 0x20 } else { 0 });
                    }
                }
                Ok(0)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
                if offset == dlpl_base(1) + DLPL_SUBLINK_CHANGE {
                    self.sublink = value;
                }
                for link in 0..GV100_MAX_LINKS {
                    if offset == dlpl_base(link as u8) + 0x3280 {
                        self.rx_err_ctrl[link] = value;
                    }
                    if offset == MINION_DL_CMD_BASE + (link as u32) * 4 {
                        if link == 2 {
                            self.dlcmd[link] = DL_CMD_READY | DL_CMD_FAULT | (value & 0xff);
                        } else {
                            self.dlcmd[link] = DL_CMD_READY | (value & 0xff);
                        }
                    }
                }
                Ok(())
            }
        }

        let mut regs = MockTrainRegs {
            sublink: 0x1234_0502,
            dlcmd: [DL_CMD_READY; GV100_MAX_LINKS],
            rx_err_ctrl: [0x0000_0301; GV100_MAX_LINKS],
            refclk_busy: true,
        };

        start_sublink_hs(&mut regs, 1);
        assert_eq!(regs.sublink, 0x1234_0506);

        regs.sublink = 0xabcd_0a02;
        start_sublink_safe(&mut regs, 1);
        assert_eq!(regs.sublink, 0xabcd_0a66);

        // `init_tlc` must unfreeze RX CRC counters (`DLPL+0x3280 &= ~0x300`, `_nv037954rm`).
        init_tlc(&mut regs, 1);
        assert_eq!(regs.rx_err_ctrl[1], 0x0000_0001);

        assert!(!enable_nvlink_refclk(&mut regs, |_| {}));
        regs.refclk_busy = false;
        assert!(enable_nvlink_refclk(&mut regs, |_| {}));

        assert!(send_dlcmd_checked(&mut regs, 0, DLCMD_INITPHY, |_| {}).is_ok());
        assert!(send_dlcmd_checked(&mut regs, 2, DLCMD_INITPHY, |_| {}).is_err());
        assert_eq!(dlcmd_poll(&mut regs, 0), DlcmdStatus::Ok);
        assert_eq!(
            dlcmd_poll(&mut regs, 2),
            DlcmdStatus::Fault(DL_CMD_READY | DL_CMD_FAULT | DLCMD_INITPHY)
        );
        regs.dlcmd[3] = 0;
        assert_eq!(dlcmd_poll(&mut regs, 3), DlcmdStatus::Busy);
    }

    struct MockTrainGpu {
        gid: u32,
        ready: bool,
        pll_mask: u8,
        refclk_mask: u8,
        phy_mask: u8,
        tlc_mask: u8,
        fail_once_mask: u8,
        exhausted_mask: u8,
        last_peer_gpu: [u32; GV100_MAX_LINKS],
        links: [crate::gpu::nvlink::NvlinkLiveLinkInfo; GV100_MAX_LINKS],
        state: [u8; GV100_MAX_LINKS],
        rxcal_done: [bool; GV100_MAX_LINKS],
        refclk_busy_mask: u8,
        refclk_switched_mask: u8,
        refclk_switch_count: [u32; GV100_MAX_LINKS],
        initpll_count: [u32; GV100_MAX_LINKS],
        initphy_count: [u32; GV100_MAX_LINKS],
        ioctrl_pll_clk_en: u32,
        ioctrl_pll_clk_en_writes: u32,
        ptrim_pll_ctrl: u32,
        ptrim_pll_ctrl_writes: u32,
        ptop_refclk_cfg: u32,
        ptop_refclk_cfg_writes: u32,
        safe_polls_remaining: [u8; GV100_MAX_LINKS],
        dlcmd_fault: [(u8, u32); 8],
        dlcmd_fault_len: usize,
        dlcmd_reg: [u32; GV100_MAX_LINKS],
        sublink_sts: [u32; GV100_MAX_LINKS],
        hs_fault_remaining: [u8; GV100_MAX_LINKS],
        hs_starts: [u8; GV100_MAX_LINKS],
        active_timeout_mask: u8,
        tx_slsm: [u8; GV100_MAX_LINKS],
        rx_slsm: [u8; GV100_MAX_LINKS],
        an0_rx: [Option<(u32, u8)>; GV100_MAX_LINKS],
        tlc_inited_mask: u8,
        safe_requested_mask: u8,
        safe_req_count: [u32; GV100_MAX_LINKS],
        an0_tx_count: [u32; GV100_MAX_LINKS],
    }

    impl MockTrainGpu {
        fn new(gid: u32) -> Self {
            Self {
                gid,
                ready: true,
                pll_mask: 0,
                refclk_mask: 0,
                phy_mask: 0,
                tlc_mask: 0,
                fail_once_mask: 0,
                exhausted_mask: 0,
                last_peer_gpu: [0; GV100_MAX_LINKS],
                links: [crate::gpu::nvlink::NvlinkLiveLinkInfo::default(); GV100_MAX_LINKS],
                state: [LINK_STATE_INIT; GV100_MAX_LINKS],
                rxcal_done: [true; GV100_MAX_LINKS],
                refclk_busy_mask: 0,
                refclk_switched_mask: 0,
                refclk_switch_count: [0; GV100_MAX_LINKS],
                initpll_count: [0; GV100_MAX_LINKS],
                initphy_count: [0; GV100_MAX_LINKS],
                ioctrl_pll_clk_en: 0,
                ioctrl_pll_clk_en_writes: 0,
                ptrim_pll_ctrl: 0,
                ptrim_pll_ctrl_writes: 0,
                ptop_refclk_cfg: 0,
                ptop_refclk_cfg_writes: 0,
                safe_polls_remaining: [0; GV100_MAX_LINKS],
                dlcmd_fault: [(0, 0); 8],
                dlcmd_fault_len: 0,
                dlcmd_reg: [DL_CMD_READY; GV100_MAX_LINKS],
                sublink_sts: [SUBLINK_CHANGE_STATUS_DONE; GV100_MAX_LINKS],
                hs_fault_remaining: [0; GV100_MAX_LINKS],
                hs_starts: [0; GV100_MAX_LINKS],
                active_timeout_mask: 0,
                tx_slsm: [SUBLINK_STATE_HS; GV100_MAX_LINKS],
                rx_slsm: [SUBLINK_STATE_HS; GV100_MAX_LINKS],
                an0_rx: [None; GV100_MAX_LINKS],
                tlc_inited_mask: 0,
                safe_requested_mask: 0,
                safe_req_count: [0; GV100_MAX_LINKS],
                an0_tx_count: [0; GV100_MAX_LINKS],
            }
        }

        fn add_dlcmd_fault(&mut self, link: u8, cmd: u32) {
            self.dlcmd_fault[self.dlcmd_fault_len] = (link, cmd);
            self.dlcmd_fault_len += 1;
        }
    }

    impl RegisterIo for MockTrainGpu {
        fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
            if offset == IOCTRL_PLL_CLK_EN {
                return Ok(self.ioctrl_pll_clk_en);
            }
            if offset == PTRIM_SYS_NVLINK_PLL_CTRL {
                return Ok(self.ptrim_pll_ctrl);
            }
            if offset == PTOP_NVLINK_REFCLK_CFG {
                return Ok(self.ptop_refclk_cfg);
            }
            for link in 0..GV100_MAX_LINKS {
                let l = link as u8;
                if offset == MINION_DL_CMD_BASE + (link as u32) * 4 {
                    return Ok(self.dlcmd_reg[link]);
                }
                if offset
                    == PTRIM_SYS_NVLINK_LINK_CLK_BASE
                        + (link as u32) * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE
                        + 4
                {
                    return Ok(if (self.refclk_busy_mask & (1u8 << link)) != 0 {
                        0x20
                    } else {
                        0
                    });
                }
                let db = dlpl_base(l);
                if offset == db + DLPL_LINK_STATE {
                    if (self.safe_requested_mask & (1u8 << link)) != 0
                        && self.safe_polls_remaining[link] > 0
                    {
                        self.safe_polls_remaining[link] -= 1;
                        if self.safe_polls_remaining[link] == 0 {
                            self.state[link] = LINK_STATE_SWCFG;
                        }
                    }
                    return Ok(u32::from(self.state[link]));
                }
                if offset == db + DLPL_RXCAL_STATUS {
                    return Ok(if self.rxcal_done[link] { 0x4 } else { 0 });
                }
                if offset == db + DLPL_SUBLINK_CHANGE {
                    return Ok(self.sublink_sts[link]);
                }
                if offset == db + DLPL_TX_SLSM_STATUS_TX {
                    return Ok(u32::from(self.tx_slsm[link]) << 4);
                }
                if offset == db + DLPL_RX_SLSM_STATUS_RX {
                    return Ok(u32::from(self.rx_slsm[link]) << 4);
                }
                if offset == db + DLPL_TX_AN0_CTRL {
                    return Ok(0x0100_0008);
                }
                if offset == db + DLPL_RX_AN0_CTRL {
                    return Ok(0x0100_0008);
                }
                if offset == db + DLPL_RX_AN0_RDATA0 {
                    return Ok(match self.an0_rx[link] {
                        Some((rg, rl)) => make_discovery_token(rg, rl) as u32,
                        None => 0,
                    });
                }
                if offset == db + DLPL_RX_AN0_RDATA1 {
                    return Ok(match self.an0_rx[link] {
                        Some((rg, rl)) => (make_discovery_token(rg, rl) >> 32) as u32,
                        None => 0,
                    });
                }
            }
            Ok(0)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
            if offset == IOCTRL_PLL_CLK_EN {
                self.ioctrl_pll_clk_en = value;
                self.ioctrl_pll_clk_en_writes = self.ioctrl_pll_clk_en_writes.saturating_add(1);
                return Ok(());
            }
            if offset == PTRIM_SYS_NVLINK_PLL_CTRL {
                self.ptrim_pll_ctrl = value;
                self.ptrim_pll_ctrl_writes = self.ptrim_pll_ctrl_writes.saturating_add(1);
                return Ok(());
            }
            if offset == PTOP_NVLINK_REFCLK_CFG {
                self.ptop_refclk_cfg = value;
                self.ptop_refclk_cfg_writes = self.ptop_refclk_cfg_writes.saturating_add(1);
                return Ok(());
            }
            for link in 0..GV100_MAX_LINKS {
                let l = link as u8;
                if offset == MINION_DL_CMD_BASE + (link as u32) * 4 {
                    let cmd = value & 0xff;
                    if cmd == DLCMD_INITPLL {
                        self.initpll_count[link] = self.initpll_count[link].saturating_add(1);
                    } else if cmd == DLCMD_INITPHY {
                        self.initphy_count[link] = self.initphy_count[link].saturating_add(1);
                    }
                    let fault = self.dlcmd_fault[..self.dlcmd_fault_len]
                        .iter()
                        .any(|&(fl, fc)| fl == l && fc == cmd);
                    self.dlcmd_reg[link] = if fault {
                        DL_CMD_READY | DL_CMD_FAULT | cmd
                    } else {
                        DL_CMD_READY | cmd
                    };
                    return Ok(());
                }
                if offset
                    == PTRIM_SYS_NVLINK_LINK_CLK_BASE
                        + (link as u32) * PTRIM_SYS_NVLINK_LINK_CLK_STRIDE
                {
                    self.refclk_switched_mask |= 1u8 << link;
                    self.refclk_switch_count[link] =
                        self.refclk_switch_count[link].saturating_add(1);
                    return Ok(());
                }
                let tb = tlc_base(l);
                if offset == tb + 0x0c00 && value == 1 {
                    self.tlc_inited_mask |= 1u8 << link;
                    return Ok(());
                }
                let db = dlpl_base(l);
                if offset == db + DLPL_LINK_CHANGE {
                    if value == 0x000f_0014 || value == 0x000f_0024 {
                        self.safe_requested_mask |= 1u8 << link;
                        self.safe_req_count[link] = self.safe_req_count[link].saturating_add(1);
                        if self.safe_polls_remaining[link] == 0 {
                            self.state[link] = LINK_STATE_SWCFG;
                        }
                    } else if value == 0x000f_0034
                        && (self.active_timeout_mask & (1u8 << link)) == 0
                    {
                        self.state[link] = LINK_STATE_ACTIVE;
                    }
                    return Ok(());
                }
                if offset == db + DLPL_TX_AN0_CTRL {
                    self.an0_tx_count[link] = self.an0_tx_count[link].saturating_add(1);
                    return Ok(());
                }
                if offset == db + DLPL_SUBLINK_CHANGE {
                    self.hs_starts[link] = self.hs_starts[link].saturating_add(1);
                    if self.hs_fault_remaining[link] > 0 {
                        self.hs_fault_remaining[link] -= 1;
                        self.sublink_sts[link] = SUBLINK_CHANGE_STATUS_FAULT;
                    } else {
                        self.sublink_sts[link] = SUBLINK_CHANGE_STATUS_DONE;
                    }
                    return Ok(());
                }
            }
            Ok(())
        }
    }

    impl NvlinkTrainDevice for MockTrainGpu {
        fn is_nvlink_ready(&self) -> bool {
            self.ready
        }
        fn gpu_id(&self) -> u32 {
            self.gid
        }
        fn pll_init_mask(&self) -> u8 {
            self.pll_mask
        }
        fn set_pll_init_mask(&mut self, mask: u8) {
            self.pll_mask = mask;
        }
        fn refclk_init_mask(&self) -> u8 {
            self.refclk_mask
        }
        fn set_refclk_init_mask(&mut self, mask: u8) {
            self.refclk_mask = mask;
        }
        fn phy_init_mask(&self) -> u8 {
            self.phy_mask
        }
        fn set_phy_init_mask(&mut self, mask: u8) {
            self.phy_mask = mask;
        }
        fn tlc_init_mask(&self) -> u8 {
            self.tlc_mask
        }
        fn set_tlc_init_mask(&mut self, mask: u8) {
            self.tlc_mask = mask;
        }
        fn fail_once_mask(&self) -> u8 {
            self.fail_once_mask
        }
        fn set_fail_once_mask(&mut self, mask: u8) {
            self.fail_once_mask = mask;
        }
        fn exhausted_mask(&self) -> u8 {
            self.exhausted_mask
        }
        fn set_exhausted_mask(&mut self, mask: u8) {
            self.exhausted_mask = mask;
        }
        fn last_peer_gpu(&self, link: u8) -> u32 {
            self.last_peer_gpu[usize::from(link)]
        }
        fn set_last_peer_gpu(&mut self, link: u8, peer_gpu_id: u32) {
            self.last_peer_gpu[usize::from(link)] = peer_gpu_id;
        }
        fn links(&self) -> &[crate::gpu::nvlink::NvlinkLiveLinkInfo; GV100_MAX_LINKS] {
            &self.links
        }
        fn links_mut(&mut self) -> &mut [crate::gpu::nvlink::NvlinkLiveLinkInfo; GV100_MAX_LINKS] {
            &mut self.links
        }
    }

    #[test]
    fn init_failures_exclude_links_and_refclk_timeout_leaves_pll_mask_unset() {
        // Test 1: Refclk timeout after successful INITPLL must NOT mark pll_init_mask and
        // must exclude those links from TLC/SAFE, allowing a clean retry on the next probe.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        g0.refclk_busy_mask = 0x3f;
        g0.an0_rx[0] = Some((0x200, 0));
        g1.an0_rx[0] = Some((0x100, 0));
        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].pll_mask, 0);
        assert_eq!(devs[0].tlc_inited_mask, 0);
        assert_eq!(devs[0].safe_requested_mask, 0);
        assert!(!devs[0].links[0].active);
        assert!(!devs[1].links[0].active);

        // Once refclk clears, the second probe retries PLL/refclk and trains link 0 cleanly.
        devs[0].refclk_busy_mask = 0;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].pll_mask, 0b01_0101);
        assert!(devs[0].links[0].active);
        assert!(devs[1].links[0].active);

        // Test 2: Individual early-stage failures on GPU 0 exclude only the affected links:
        // L0: INITRXTERM fault; L1: INITPHY fault; L2/L3: INITPLL fault on master L2;
        // L4: RXCAL timeout; L5: INITLANEENABLE fault (on a 2nd run, INITDLPL fault).
        let mut a = MockTrainGpu::new(0x300);
        let mut b = MockTrainGpu::new(0x400);
        a.add_dlcmd_fault(0, DLCMD_INITRXTERM);
        a.add_dlcmd_fault(1, DLCMD_INITPHY);
        a.add_dlcmd_fault(2, DLCMD_INITPLL);
        a.rxcal_done[4] = false;
        a.add_dlcmd_fault(5, DLCMD_INITLANEENABLE);
        for l in 0..GV100_MAX_LINKS {
            a.an0_rx[l] = Some((0x400, l as u8));
            b.an0_rx[l] = Some((0x300, l as u8));
        }
        let mut pair = [a, b];
        train_gv100_nvlink_devices(&mut pair, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(pair[0].tlc_inited_mask, 0);
        assert_eq!(pair[0].safe_requested_mask, 0);
        assert_eq!(pair[0].pll_mask & (1 << 2), 0);
        for l in 0..GV100_MAX_LINKS {
            assert!(!pair[0].links[l].active);
            assert!(!pair[1].links[l].active);
        }

        // INITDLPL failure on link 5 must likewise exclude link 5 from TLC/SAFE/active while
        // allowing healthy link 0 to come up.
        let mut c = MockTrainGpu::new(0x500);
        let mut d = MockTrainGpu::new(0x600);
        c.add_dlcmd_fault(5, DLCMD_INITDLPL);
        c.an0_rx[0] = Some((0x600, 0));
        d.an0_rx[0] = Some((0x500, 0));
        c.an0_rx[5] = Some((0x600, 5));
        d.an0_rx[5] = Some((0x500, 5));
        let mut pair2 = [c, d];
        train_gv100_nvlink_devices(&mut pair2, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(pair2[0].tlc_inited_mask & (1 << 5), 0);
        assert_eq!(pair2[0].safe_requested_mask & (1 << 5), 0);
        assert!(!pair2[0].links[5].active);
        assert!(!pair2[1].links[5].active);
        assert!(pair2[0].links[0].active);
        assert!(pair2[1].links[0].active);
    }

    #[test]
    fn asymmetric_discovery_is_rejected_and_hs_retry_never_trains_unconfirmed_peer() {
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        // Link 0 on GPU 0 sees GPU 1 link 0, but GPU 1 link 0 does NOT see GPU 0 link 0.
        g0.an0_rx[0] = Some((0x200, 0));
        g1.an0_rx[0] = None;
        // Link 1 on GPU 0 sees GPU 1 link 2, which is already ACTIVE to another peer!
        g0.an0_rx[1] = Some((0x200, 2));
        g1.links[2].active = true;
        g1.links[2].remote_gpu_id = 0x999;
        g1.links[2].remote_link = 2;
        g1.state[2] = LINK_STATE_ACTIVE;
        // Link 3 <-> Link 3 is reciprocally confirmed, with a transient HS FAULT on attempt 0.
        g0.an0_rx[3] = Some((0x200, 3));
        g1.an0_rx[3] = Some((0x100, 3));
        g0.hs_fault_remaining[3] = 1;

        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        // Unconfirmed / asymmetric endpoints never issue HS and have remote metadata cleared.
        assert_eq!(devs[0].hs_starts[0], 0);
        assert_eq!(devs[1].hs_starts[0], 0);
        assert_eq!(devs[0].links[0].remote_gpu_id, 0);
        assert_eq!(devs[0].hs_starts[1], 0);
        assert_eq!(devs[1].hs_starts[2], 0);
        assert_eq!(devs[0].links[1].remote_gpu_id, 0);
        assert!(devs[1].links[2].active);
        assert_eq!(devs[1].links[2].remote_gpu_id, 0x999);

        // Reciprocal link 3 <-> 3 retried both ends symmetrically (2 HS starts) and succeeded.
        assert_eq!(devs[0].hs_starts[3], 2);
        assert_eq!(devs[1].hs_starts[3], 2);
        assert!(devs[0].links[3].active);
        assert!(devs[1].links[3].active);
    }

    #[test]
    fn step6_active_timeout_and_sublink_hs_mismatch_symmetrically_drop_both_ends() {
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        // Pair 0<->0: healthy sibling link (must become ACTIVE on both sides).
        g0.an0_rx[0] = Some((0x200, 0));
        g1.an0_rx[0] = Some((0x100, 0));
        // Pair 1<->1: GPU 0 reaches ACTIVE+HS, GPU 1 times out in SWCFG -> BOTH must drop.
        g0.an0_rx[1] = Some((0x200, 1));
        g1.an0_rx[1] = Some((0x100, 1));
        g1.active_timeout_mask |= 1u8 << 1;
        // Pair 2<->2: both reach ACTIVE, but GPU 1 RX SLSM is stuck in SAFE (not HS) -> BOTH must drop.
        g0.an0_rx[2] = Some((0x200, 2));
        g1.an0_rx[2] = Some((0x100, 2));
        g1.rx_slsm[2] = 0x06; // SAFE, not HS

        let mut devs = [g0, g1];
        let mut logged = [(0u32, 0u32); 16];
        let mut logged_len = 0usize;
        train_gv100_nvlink_devices(
            &mut devs,
            |_| {},
            |_, _, _, _| {},
            |gid, link, _, _, _, _| {
                if logged_len < logged.len() {
                    logged[logged_len] = (gid, link);
                    logged_len += 1;
                }
            },
        );

        assert!(devs[0].links[0].active);
        assert!(devs[1].links[0].active);
        // Only surviving pair 0<->0 may be logged as ACTIVE; dropped pairs 1 and 2 must NOT be.
        assert_eq!(logged_len, 2);
        assert!(logged[..logged_len].contains(&(0x100, 0)));
        assert!(logged[..logged_len].contains(&(0x200, 0)));

        // Neither GPU 0 nor GPU 1 may publish link 1 or link 2.
        for bad in [1usize, 2usize] {
            assert!(!devs[0].links[bad].active, "gpu0 link {bad} leaked active");
            assert!(!devs[1].links[bad].active, "gpu1 link {bad} leaked active");
            assert_eq!(devs[0].links[bad].remote_gpu_id, 0);
            assert_eq!(devs[1].links[bad].remote_gpu_id, 0);
        }
    }

    #[test]
    fn refclk_failure_and_initpll_fault_isolate_failed_pll_pair_without_disabling_healthy_links() {
        // Case A: Single stuck slave refclk (L5) must NOT disable healthy L0..L4.
        let mut a = MockTrainGpu::new(0x100);
        let mut b = MockTrainGpu::new(0x200);
        a.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            a.an0_rx[l] = Some((0x200, l as u8));
            b.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [a, b];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        for l in 0..5 {
            assert!(devs[0].links[l].active, "healthy link {l} should train");
            assert!(
                devs[1].links[l].active,
                "peer healthy link {l} should train"
            );
        }
        assert!(!devs[0].links[5].active);
        assert!(!devs[1].links[5].active);

        // Case B: Master L2 faults INITPLL while L2/L3 refclk stays busy: `enable_nvlink_refclk_mask`
        // must NOT switch or poll L2/L3, and healthy pairs (0,1) + (4,5) must train cleanly.
        let mut c = MockTrainGpu::new(0x300);
        let mut d = MockTrainGpu::new(0x400);
        c.add_dlcmd_fault(2, DLCMD_INITPLL);
        c.refclk_busy_mask = (1u8 << 2) | (1u8 << 3);
        for l in 0..GV100_MAX_LINKS {
            c.an0_rx[l] = Some((0x400, l as u8));
            d.an0_rx[l] = Some((0x300, l as u8));
        }
        let mut pair = [c, d];
        train_gv100_nvlink_devices(&mut pair, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(
            pair[0].refclk_switched_mask & ((1u8 << 2) | (1u8 << 3)),
            0,
            "failed INITPLL pair L2/L3 must not have PTRIM clock switched"
        );
        assert_eq!(pair[0].pll_mask, (1u8 << 0) | (1u8 << 4));
        for l in [0usize, 1, 4, 5] {
            assert!(pair[0].links[l].active, "healthy link {l} must train");
            assert!(pair[1].links[l].active, "peer healthy link {l} must train");
        }
        for l in [2usize, 3] {
            assert!(!pair[0].links[l].active);
            assert!(!pair[1].links[l].active);
        }

        // Case C: Shared PLL master L4 times out on refclk -> both L4 and slave L5 excluded,
        // `pll_mask` bit 4 stays clear for retry, while L0..L3 train cleanly.
        let mut e = MockTrainGpu::new(0x500);
        let mut f = MockTrainGpu::new(0x600);
        e.refclk_busy_mask = 1u8 << 4;
        for l in 0..GV100_MAX_LINKS {
            e.an0_rx[l] = Some((0x600, l as u8));
            f.an0_rx[l] = Some((0x500, l as u8));
        }
        let mut pair3 = [e, f];
        train_gv100_nvlink_devices(&mut pair3, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(pair3[0].pll_mask, (1u8 << 0) | (1u8 << 2));
        for l in 0..4 {
            assert!(pair3[0].links[l].active);
            assert!(pair3[1].links[l].active);
        }
        for l in [4usize, 5] {
            assert!(!pair3[0].links[l].active);
            assert!(!pair3[1].links[l].active);
        }
    }

    #[test]
    fn reloaded_hardware_active_links_wait_for_swcfg_before_discovery() {
        // Fails before fix: links already in hardware ACTIVE with cleared software metadata
        // received `request_active_to_safe` without being added to `pending_safe_mask`, so
        // the post-1d SWCFG poll was skipped and discovery missed asynchronous transitions.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        for l in 0..GV100_MAX_LINKS {
            g0.state[l] = LINK_STATE_ACTIVE;
            g1.state[l] = LINK_STATE_ACTIVE;
            // Require 4 LINK_STATE reads after `request_active_to_safe` before reaching SWCFG.
            g0.safe_polls_remaining[l] = 4;
            g1.safe_polls_remaining[l] = 4;
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].safe_requested_mask, GV100_LINK_MASK);
        assert_eq!(devs[1].safe_requested_mask, GV100_LINK_MASK);
        assert_eq!(devs[0].safe_polls_remaining, [0; GV100_MAX_LINKS]);
        assert_eq!(devs[1].safe_polls_remaining, [0; GV100_MAX_LINKS]);
        for l in 0..GV100_MAX_LINKS {
            assert!(
                devs[0].links[l].active && devs[1].links[l].active,
                "reloaded hardware-ACTIVE link {l} must wait for SWCFG and re-train to ACTIVE"
            );
        }
    }

    #[test]
    fn second_probe_rearms_previously_unpaired_link_without_disturbing_active_links() {
        // Probe 1: GPU 0 & GPU 1 ready (link 0<->0 active), GPU 2 not ready yet (link 1 unpaired).
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        let mut g2 = MockTrainGpu::new(0x300);
        g2.ready = false;
        g0.an0_rx[0] = Some((0x200, 0));
        g1.an0_rx[0] = Some((0x100, 0));
        // Link 1 on GPU 0 stays stuck in HWCFG while GPU 2 is offline.
        g0.state[1] = LINK_STATE_HWCFG;

        let mut devs = [g0, g1, g2];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[0].active);
        assert!(devs[1].links[0].active);
        assert!(!devs[0].links[1].active);

        // Probe 2: GPU 2 comes online paired with GPU 0 link 1.
        devs[2].ready = true;
        devs[0].state[1] = LINK_STATE_HWCFG;
        devs[0].an0_rx[1] = Some((0x300, 1));
        devs[2].an0_rx[1] = Some((0x100, 1));
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert!(devs[0].links[0].active);
        assert_eq!(devs[0].hs_starts[0], 1); // already-active link 0 undisturbed
        assert!(devs[0].links[1].active);
        assert!(devs[2].links[1].active);
        assert_eq!(devs[0].links[1].remote_gpu_id, 0x300);
        assert_eq!(devs[2].links[1].remote_gpu_id, 0x100);
    }

    #[test]
    fn slave_refclk_timeout_retries_only_slave_on_next_probe_without_disturbing_master() {
        // Probe 1: Master L4 refclk succeeds while slave L5 refclk times out.
        // L4 must train ACTIVE; L5 must stay excluded from INITPHY and remain inactive.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        g0.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert!(devs[0].links[4].active && devs[1].links[4].active);
        assert!(!devs[0].links[5].active && !devs[1].links[5].active);
        assert_eq!(devs[0].initpll_count[4], 1);
        assert_eq!(devs[0].refclk_switch_count[4], 1);
        assert_eq!(devs[0].refclk_switch_count[5], 1);
        assert_eq!(devs[0].initphy_count[4], 1);
        assert_eq!(devs[0].initphy_count[5], 0);
        assert_eq!(devs[0].hs_starts[4], 1);

        // Probe 2: Slave L5 refclk clears. Must retry ONLY L5 refclk, never re-send INITPLL
        // or refclk/INITPHY/HS on healthy master L4, and bring L5 cleanly to ACTIVE.
        devs[0].refclk_busy_mask = 0;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert_eq!(
            devs[0].initpll_count[4], 1,
            "healthy master L4 must not receive a second INITPLL"
        );
        assert_eq!(
            devs[0].refclk_switch_count[4], 1,
            "healthy master L4 must not re-switch refclk"
        );
        assert_eq!(
            devs[0].refclk_switch_count[5], 2,
            "slave L5 must retry refclk on Probe 2"
        );
        assert_eq!(devs[0].initphy_count[4], 1);
        assert_eq!(devs[0].initphy_count[5], 1);
        assert_eq!(devs[0].hs_starts[4], 1);
        assert!(devs[0].links[4].active && devs[1].links[4].active);
        assert!(devs[0].links[5].active && devs[1].links[5].active);
    }

    #[test]
    fn persistent_slave_refclk_timeout_keeps_slave_out_of_initphy_and_inactive() {
        // Slave L5 refclk stays busy across Probe 1 and Probe 2.
        // L5 must never enter INITPHY, TLC, SAFE, or ACTIVE on either probe.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        g0.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[4].active);
        assert!(!devs[0].links[5].active);
        assert_eq!(devs[0].initphy_count[5], 0);

        // Probe 2 with L5 still busy: retry L5 refclk only, do NOT bypass refclk into INITPHY.
        let mut warns = [(0u32, 0u32); 16];
        let mut warn_len = 0usize;
        train_gv100_nvlink_devices(
            &mut devs,
            |_| {},
            |_, link, stage, _| {
                if warn_len < warns.len() {
                    warns[warn_len] = (link, stage);
                    warn_len += 1;
                }
            },
            |_, _, _, _, _, _| {},
        );

        assert_eq!(devs[0].initpll_count[4], 1);
        assert_eq!(devs[0].refclk_switch_count[4], 1);
        assert_eq!(devs[0].refclk_switch_count[5], 2);
        assert_eq!(
            devs[0].initphy_count[5], 0,
            "slave L5 whose refclk still failed must never enter INITPHY"
        );
        assert_eq!(devs[0].tlc_inited_mask & (1u8 << 5), 0);
        assert_eq!(devs[0].safe_requested_mask & (1u8 << 5), 0);
        assert!(!devs[0].links[5].active);
        assert!(!devs[1].links[5].active);
        assert!(devs[0].links[4].active && devs[1].links[4].active);
        assert!(warns[..warn_len].contains(&(5, STAGE_REFCLK)));
    }

    #[test]
    fn master_already_active_switches_and_gates_unclocked_slave_refclk() {
        // Master L4 is already hardware ACTIVE while slave L5 starts in LINK_STATE_INIT.
        // Shared PLL is already in use, so L4 must never receive INITPLL or a refclk switch,
        // while unclocked slave L5 must still run and pass refclk before entering INITPHY.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        g0.state[4] = LINK_STATE_ACTIVE;
        g1.state[4] = LINK_STATE_ACTIVE;
        g0.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [g0, g1];

        // Probe 1: L5 refclk is busy -> L5 attempts refclk, fails, and stays out of INITPHY.
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(
            devs[0].initpll_count[4], 0,
            "hardware-ACTIVE master L4 must not receive INITPLL"
        );
        assert_eq!(
            devs[0].refclk_switch_count[4], 0,
            "hardware-ACTIVE master L4 must not re-switch refclk"
        );
        assert_eq!(
            devs[0].refclk_switch_count[5], 1,
            "unclocked slave L5 must attempt refclk even when master L4 is already ACTIVE"
        );
        assert_eq!(
            devs[0].initphy_count[5], 0,
            "slave L5 must not enter INITPHY while its refclk timed out"
        );
        assert!(devs[0].links[4].active && devs[1].links[4].active);
        assert!(!devs[0].links[5].active && !devs[1].links[5].active);

        // Probe 2: L5 refclk clears -> retries ONLY L5 refclk, still zero INITPLL on L4,
        // and trains L5 cleanly to ACTIVE.
        devs[0].refclk_busy_mask = 0;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].initpll_count[4], 0);
        assert_eq!(devs[0].refclk_switch_count[4], 0);
        assert_eq!(devs[0].refclk_switch_count[5], 2);
        assert_eq!(devs[0].initphy_count[5], 1);
        assert!(devs[0].links[4].active && devs[1].links[4].active);
        assert!(devs[0].links[5].active && devs[1].links[5].active);
    }

    #[test]
    fn reloaded_swcfg_and_active_links_skip_pll_and_refclk_and_retrain() {
        // Driver reload: L0..L2 already hardware SWCFG, L3..L5 already hardware ACTIVE.
        // None may be blocked by refclk tracking, and none may receive INITPLL or refclk writes.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        for l in 0..3 {
            g0.state[l] = LINK_STATE_SWCFG;
            g1.state[l] = LINK_STATE_SWCFG;
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        for l in 3..GV100_MAX_LINKS {
            g0.state[l] = LINK_STATE_ACTIVE;
            g1.state[l] = LINK_STATE_ACTIVE;
            g0.safe_polls_remaining[l] = 4;
            g1.safe_polls_remaining[l] = 4;
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert_eq!(devs[0].initpll_count, [0; GV100_MAX_LINKS]);
        assert_eq!(devs[0].refclk_switch_count, [0; GV100_MAX_LINKS]);
        assert_eq!(devs[0].initphy_count, [0; GV100_MAX_LINKS]);
        assert_eq!(devs[0].safe_requested_mask, 0b11_1000);
        assert_eq!(devs[1].safe_requested_mask, 0b11_1000);
        assert_eq!(devs[0].safe_polls_remaining, [0; GV100_MAX_LINKS]);
        assert_eq!(devs[1].safe_polls_remaining, [0; GV100_MAX_LINKS]);
        for l in 0..GV100_MAX_LINKS {
            assert!(
                devs[0].links[l].active && devs[1].links[l].active,
                "reloaded link {l} must not be blocked and must train ACTIVE"
            );
        }
    }

    #[test]
    fn active_card_slave_refclk_retry_skips_unchanged_shared_pll_writes() {
        // Probe 1 (no ACTIVE link on the card yet): master L4 trains ACTIVE while slave L5
        // refclk times out. All three card-wide shared registers must be written once.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        g0.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert!(devs[0].links[4].active && devs[1].links[4].active);
        assert!(!devs[0].links[5].active && !devs[1].links[5].active);
        assert_eq!(devs[0].ioctrl_pll_clk_en_writes, 1);
        assert_eq!(devs[0].ptrim_pll_ctrl_writes, 1);
        assert_eq!(devs[0].ptop_refclk_cfg_writes, 1);
        assert_eq!(devs[0].ioctrl_pll_clk_en, 0x0000_0040);
        assert_eq!(devs[0].ptrim_pll_ctrl, 0x0000_1000);
        assert_eq!(devs[0].ptop_refclk_cfg, 0x0000_1c17);

        // Probe 2: master L4 is already ACTIVE and all three card-wide registers already hold
        // their target values. Retrying only slave L5 must NOT re-write any of the three
        // card-wide registers, must still write L5's per-link clock register, and must train
        // L5 cleanly to ACTIVE.
        devs[0].refclk_busy_mask = 0;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert_eq!(
            devs[0].ioctrl_pll_clk_en_writes, 1,
            "IOCTRL_PLL_CLK_EN (0x00a0_0800) must not be re-written while a link is ACTIVE and value matches"
        );
        assert_eq!(
            devs[0].ptrim_pll_ctrl_writes, 1,
            "PTRIM_SYS_NVLINK_PLL_CTRL (0x0013_2410) must not be re-written while a link is ACTIVE and value matches"
        );
        assert_eq!(
            devs[0].ptop_refclk_cfg_writes, 1,
            "PTOP_NVLINK_REFCLK_CFG (0x0002_2424) must not be re-written while a link is ACTIVE and value matches"
        );
        assert_eq!(devs[0].refclk_switch_count[4], 1);
        assert_eq!(devs[0].refclk_switch_count[5], 2);
        assert_eq!(devs[0].hs_starts[4], 1);
        assert!(devs[0].links[4].active && devs[1].links[4].active);
        assert!(devs[0].links[5].active && devs[1].links[5].active);

        // Contrast case: when NO link on the card is ACTIVE (initial bring-up), even if the
        // three shared registers already read back target values, all three writes still run.
        let mut cold0 = MockTrainGpu::new(0x300);
        let mut cold1 = MockTrainGpu::new(0x400);
        cold0.ioctrl_pll_clk_en = 0x0000_0040;
        cold0.ptrim_pll_ctrl = 0x0000_1000;
        cold0.ptop_refclk_cfg = 0x0000_1c17;
        cold0.an0_rx[0] = Some((0x400, 0));
        cold1.an0_rx[0] = Some((0x300, 0));
        let mut cold = [cold0, cold1];
        train_gv100_nvlink_devices(&mut cold, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(cold[0].ioctrl_pll_clk_en_writes, 1);
        assert_eq!(cold[0].ptrim_pll_ctrl_writes, 1);
        assert_eq!(cold[0].ptop_refclk_cfg_writes, 1);
        assert!(cold[0].links[0].active && cold[1].links[0].active);
    }

    #[test]
    fn active_card_slave_refclk_retry_rewrites_modified_shared_pll_regs() {
        // Probe 1: master L4 trains ACTIVE while slave L5 refclk times out; all three shared
        // registers are programmed once.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        g0.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[4].active && !devs[0].links[5].active);
        assert_eq!(devs[0].ioctrl_pll_clk_en_writes, 1);
        assert_eq!(devs[0].ptrim_pll_ctrl_writes, 1);
        assert_eq!(devs[0].ptop_refclk_cfg_writes, 1);

        // Mutate all three shared registers before Probe 2 (including stray bit 13 on
        // PTOP_NVLINK_REFCLK_CFG which must be cleared by `& 0xffff_c3f8`).
        devs[0].ioctrl_pll_clk_en = 0;
        devs[0].ptrim_pll_ctrl = 0;
        devs[0].ptop_refclk_cfg = 0x0000_2000 | 0x0000_1c07;
        devs[0].refclk_busy_mask = 0;

        // Probe 2: because every shared register differs from its target value, all three must
        // be re-written even though L4 is ACTIVE, restoring target bits and training L5 ACTIVE.
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert_eq!(devs[0].ioctrl_pll_clk_en_writes, 2);
        assert_eq!(devs[0].ptrim_pll_ctrl_writes, 2);
        assert_eq!(devs[0].ptop_refclk_cfg_writes, 2);
        assert_eq!(devs[0].ioctrl_pll_clk_en, 0x0000_0040);
        assert_eq!(devs[0].ptrim_pll_ctrl, 0x0000_1000);
        assert_eq!(devs[0].ptop_refclk_cfg, 0x0000_1c17);
        assert_eq!(devs[0].hs_starts[4], 1);
        assert!(devs[0].links[4].active && devs[1].links[4].active);
        assert!(devs[0].links[5].active && devs[1].links[5].active);

        // Single-register drift check: only PTOP_NVLINK_REFCLK_CFG differs on a second card
        // where L4 is already ACTIVE and L5 retries refclk -> only PTOP_NVLINK_REFCLK_CFG is
        // re-written; the other two unchanged registers are skipped.
        let mut h0 = MockTrainGpu::new(0x500);
        let mut h1 = MockTrainGpu::new(0x600);
        h0.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            h0.an0_rx[l] = Some((0x600, l as u8));
            h1.an0_rx[l] = Some((0x500, l as u8));
        }
        let mut pair = [h0, h1];
        train_gv100_nvlink_devices(&mut pair, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        pair[0].ptop_refclk_cfg = 0x0000_2000 | 0x0000_1c17; // stray bit 13 only
        pair[0].refclk_busy_mask = 0;
        train_gv100_nvlink_devices(&mut pair, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert_eq!(pair[0].ioctrl_pll_clk_en_writes, 1);
        assert_eq!(pair[0].ptrim_pll_ctrl_writes, 1);
        assert_eq!(pair[0].ptop_refclk_cfg_writes, 2);
        assert_eq!(pair[0].ptop_refclk_cfg, 0x0000_1c17);
        assert!(pair[0].links[5].active && pair[1].links[5].active);
    }

    #[test]
    fn persistent_link_failures_stop_retrying_after_bounded_probes() {
        // GPU 0 + GPU 1 probe first; GPU 2 arrives late on Probe 4 (paired with GPU 0 link 4).
        // Persistent failures on GPU 0:
        // - L2: persistent INITPHY DLCMD fault
        // - L3: persistent HS fault across all 3 symmetric attempts per probe
        // - L5: persistent slave refclk busy timeout
        // Healthy links:
        // - L0, L1: train ACTIVE on Probe 1
        // - L4: unpaired on Probes 1..3, must still train cleanly when GPU 2 arrives on Probe 4
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        let mut g2 = MockTrainGpu::new(0x300);
        g2.ready = false;

        g0.add_dlcmd_fault(2, DLCMD_INITPHY);
        g0.hs_fault_remaining[3] = 20;
        g0.refclk_busy_mask = 1u8 << 5;
        g0.state[4] = LINK_STATE_HWCFG;

        for l in [0usize, 1, 2, 3, 5] {
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }

        let mut devs = [g0, g1, g2];

        // Probe 1: first attempt for all links.
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[0].active && devs[1].links[0].active);
        assert!(devs[0].links[1].active && devs[1].links[1].active);
        assert_eq!(devs[0].initphy_count[2], 1);
        assert_eq!(devs[0].hs_starts[3], 3);
        assert_eq!(devs[1].hs_starts[3], 3);
        assert_eq!(devs[0].refclk_switch_count[5], 1);
        assert!(!devs[0].links[4].active);

        // Probe 2: one bounded retry for transient failures; persistent failures exhaust here
        // and emit one quarantine log per link with GPU ID, link ID, and last failing stage.
        devs[0].state[4] = LINK_STATE_HWCFG;
        let mut probe2_quarantined = [(0u32, 0u32, 0u32); 8];
        let mut probe2_q_len = 0usize;
        train_gv100_nvlink_devices(
            &mut devs,
            |_| {},
            |gid, link, stage, raw| {
                if stage == STAGE_LINK_QUARANTINED && probe2_q_len < probe2_quarantined.len() {
                    probe2_quarantined[probe2_q_len] = (gid, link, raw);
                    probe2_q_len += 1;
                }
            },
            |_, _, _, _, _, _| {},
        );
        assert_eq!(devs[0].initphy_count[2], 2);
        assert_eq!(devs[0].hs_starts[3], 6);
        assert_eq!(devs[1].hs_starts[3], 6);
        assert_eq!(devs[0].refclk_switch_count[5], 2);
        assert_eq!(probe2_q_len, 4);
        assert!(probe2_quarantined[..probe2_q_len].contains(&(0x100, 2, STAGE_INITPHY)));
        assert!(probe2_quarantined[..probe2_q_len].contains(&(0x100, 3, STAGE_SUBLINK_HS)));
        assert!(probe2_quarantined[..probe2_q_len].contains(&(0x200, 3, STAGE_SUBLINK_HS)));
        assert!(probe2_quarantined[..probe2_q_len].contains(&(0x100, 5, STAGE_REFCLK)));
        assert_eq!(devs[0].exhausted_mask, (1 << 2) | (1 << 3) | (1 << 5));
        assert_eq!(devs[1].exhausted_mask, 1 << 3);

        // Probe 3: exhausted links must NOT retry early-init, refclk, or HS again.
        let mut probe3_delay_us = 0u64;
        let mut probe3_warns = 0u32;
        train_gv100_nvlink_devices(
            &mut devs,
            |us| probe3_delay_us += u64::from(us),
            |_, _, _, _| probe3_warns += 1,
            |_, _, _, _, _, _| {},
        );
        assert_eq!(
            devs[0].initphy_count[2], 2,
            "persistently faulting INITPHY link L2 must stop retrying after 2 failed probes"
        );
        assert_eq!(
            devs[0].refclk_switch_count[5], 2,
            "persistently timing-out refclk link L5 must stop retrying after 2 failed probes"
        );
        assert_eq!(
            devs[0].hs_starts[3], 6,
            "persistently failing HS link L3 must stop retrying after 2 failed probes"
        );
        assert_eq!(devs[1].hs_starts[3], 6);
        assert_eq!(probe3_warns, 0);
        assert!(
            probe3_delay_us <= 20_000,
            "exhausted links must not burn refclk/DLCMD/HS timeouts on Probe 3 (got {probe3_delay_us} us)"
        );

        // Probe 4: GPU 2 comes online on link 4; healthy unpaired L4 must still train cleanly
        // while exhausted L2/L3/L5 stay skipped and active L0/L1 remain undisturbed.
        devs[2].ready = true;
        devs[0].an0_rx[4] = Some((0x300, 4));
        devs[2].an0_rx[4] = Some((0x100, 4));
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert!(devs[0].links[4].active && devs[2].links[4].active);
        assert_eq!(devs[0].initphy_count[2], 2);
        assert_eq!(devs[0].refclk_switch_count[5], 2);
        assert_eq!(devs[0].hs_starts[3], 6);
        assert_eq!(devs[1].hs_starts[3], 6);
        assert!(!devs[0].links[2].active && !devs[0].links[3].active && !devs[0].links[5].active);
        assert_eq!(devs[0].hs_starts[0], 1);
        assert_eq!(devs[0].hs_starts[1], 1);
    }

    #[test]
    fn unprobed_peer_does_not_count_toward_link_failure_cap() {
        // GPU 0 + GPU 1 probe while GPU 2 remains offline across 4 consecutive probes
        // (more than the 2-probe failure cap). Unpaired links on GPU 0 covering all three
        // unprobed-peer states (HWCFG never reaching SWCFG, SWCFG with no AN0 token, and
        // SWCFG with one-sided non-reciprocal AN0) must never increment failure counters.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        let mut g2 = MockTrainGpu::new(0x300);
        g2.ready = false;

        g0.an0_rx[0] = Some((0x200, 0));
        g1.an0_rx[0] = Some((0x100, 0));
        // L2 stays stuck in HWCFG until peer GPU 2 starts; L3 has no AN0 token;
        // L4 sees a one-sided token from offline GPU 2.
        g0.safe_polls_remaining[2] = 200;
        g0.an0_rx[4] = Some((0x300, 4));

        let mut devs = [g0, g1, g2];
        let mut quarantined = 0u32;
        for _ in 0..4 {
            devs[0].state[2] = LINK_STATE_HWCFG;
            devs[0].safe_polls_remaining[2] = 200;
            devs[0].safe_requested_mask &= !(1 << 2);
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |_, _, stage, _| {
                    if stage == STAGE_LINK_QUARANTINED {
                        quarantined += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
            assert_eq!(devs[0].fail_once_mask, 0);
            assert_eq!(devs[0].exhausted_mask, 0);
        }
        assert_eq!(quarantined, 0);

        // Probe 5: GPU 2 comes online and pairs on L2, L3, L4 -> all three train ACTIVE.
        devs[2].ready = true;
        devs[0].safe_polls_remaining[2] = 0;
        for l in [2usize, 3, 4] {
            devs[0].an0_rx[l] = Some((0x300, l as u8));
            devs[2].an0_rx[l] = Some((0x100, l as u8));
        }
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        for l in [2usize, 3, 4] {
            assert!(
                devs[0].links[l].active && devs[2].links[l].active,
                "healthy link {l} waiting on late-probing peer must train ACTIVE"
            );
        }
        assert_eq!(devs[0].fail_once_mask, 0);
        assert_eq!(devs[0].exhausted_mask, 0);
    }

    #[test]
    fn link_failure_counter_resets_on_training_success_and_engine_reset() {
        // Part 1: A single transient failure sets `fail_once_mask`, and succeeding on the
        // next probe clears `fail_once_mask` back to 0 so a future transient failure is not
        // prematurely quarantined.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        g0.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            g0.an0_rx[l] = Some((0x200, l as u8));
            g1.an0_rx[l] = Some((0x100, l as u8));
        }
        let mut devs = [g0, g1];

        // Probe 1: L5 refclk times out once.
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].fail_once_mask, 1u8 << 5);
        assert_eq!(devs[0].exhausted_mask, 0);

        // Probe 2: L5 recovers and trains ACTIVE -> failure counter resets to 0.
        devs[0].refclk_busy_mask = 0;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[5].active && devs[1].links[5].active);
        assert_eq!(devs[0].fail_once_mask, 0);
        assert_eq!(devs[0].exhausted_mask, 0);

        // Part 2: Quarantine a persistently failing link across 2 probes, then simulate
        // resetting ONLY the failing GPU via the test-only helper
        // `simulate_single_gpu_reset_for_reprobe` (which invokes production
        // `clear_peer_link_failures` without manually touching the peer's state; the
        // production `LiveEnginePool::deactivate_gpu` path is verified by
        // `rmapi_engine::tests::single_gpu_deactivate_clears_peer_quarantine_for_that_gpu`)
        // and verify recovery to ACTIVE.
        let mut r0 = MockTrainGpu::new(0x300);
        let mut r1 = MockTrainGpu::new(0x400);
        r0.refclk_busy_mask = 1u8 << 5;
        for l in 0..GV100_MAX_LINKS {
            r0.an0_rx[l] = Some((0x400, l as u8));
            r1.an0_rx[l] = Some((0x300, l as u8));
        }
        let mut pair = [r0, r1];
        train_gv100_nvlink_devices(&mut pair, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        train_gv100_nvlink_devices(&mut pair, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(pair[0].exhausted_mask, 1u8 << 5);
        assert!(!pair[0].links[5].active);

        simulate_single_gpu_reset_for_reprobe(&mut pair, 0x300);
        pair[0].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
        pair[0].safe_requested_mask = 0;
        pair[0].refclk_busy_mask = 0;
        train_gv100_nvlink_devices(&mut pair, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(pair[0].links[5].active && pair[1].links[5].active);
        assert_eq!(pair[0].fail_once_mask, 0);
        assert_eq!(pair[0].exhausted_mask, 0);
    }

    /// Test-only helper simulating a single GPU's NVLink state teardown on mock devices
    /// while invoking the production [`clear_peer_link_failures`] logic for surviving peers.
    /// The real production reset paths are tested by
    /// `rmapi_engine::tests::single_gpu_deactivate_clears_peer_quarantine_for_that_gpu`
    /// (`LiveEnginePool::deactivate_gpu`) and
    /// `rmapi_engine::tests::in_place_activate_clears_known_peer_quarantine_only`
    /// (in-place `LiveEnginePool::activate`).
    fn simulate_single_gpu_reset_for_reprobe<D: NvlinkTrainDevice>(
        devices: &mut [D],
        reset_gpu_id: u32,
    ) {
        if reset_gpu_id == 0 {
            return;
        }
        let n = devices.len().min(MAX_NVL_TRAIN_ENGINES);
        clear_peer_link_failures(devices, reset_gpu_id);
        for dev in devices.iter_mut().take(n) {
            if dev.gpu_id() != reset_gpu_id {
                continue;
            }
            dev.set_pll_init_mask(0);
            dev.set_refclk_init_mask(0);
            dev.set_phy_init_mask(0);
            dev.set_tlc_init_mask(0);
            dev.set_fail_once_mask(0);
            dev.set_exhausted_mask(0);
            for link in 0..(GV100_MAX_LINKS as u8) {
                dev.set_last_peer_gpu(link, 0);
                let slot = &mut dev.links_mut()[usize::from(link)];
                slot.active = false;
                slot.remote_gpu_id = 0;
                slot.remote_link = 0;
            }
        }
    }

    #[test]
    fn single_gpu_reset_recovers_both_ends_after_mutual_quarantine() {
        // Three GPUs:
        // - g0.L1: local-only Stage-1a INITPHY fault twice (`last_peer_gpu[1] == 0`) ->
        //   quarantined on g0 only, and MUST stay quarantined when GPU 1 resets.
        // - g0.L2 <-> g1.L2: peer-influenced Stage-1b RXCAL timeout twice with unknown peer
        //   (`last_peer_gpu[2] == 0`) -> NOT quarantined; recovers as soon as RXCAL succeeds.
        // - g0.L3 <-> g1.L3: both endpoints fail HS across 2 probes -> BOTH quarantined and
        //   `record_and_drop_failed_pairs` zeroes `remote_gpu_id` on both, while `last_peer_gpu` keeps
        //   the peer mapping so resetting GPU 1 un-quarantines both ends.
        // - g0.L5 <-> g2.L5: both endpoints fail HS across 2 probes -> BOTH quarantined
        //   against unrelated GPU 2 (`last_peer_gpu[5] == 0x300` / `0x100`), untouched by GPU 1.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        let mut g2 = MockTrainGpu::new(0x300);

        g0.an0_rx[0] = Some((0x200, 0));
        g1.an0_rx[0] = Some((0x100, 0));
        g0.an0_rx[1] = Some((0x200, 1));
        g1.an0_rx[1] = Some((0x100, 1));
        g0.an0_rx[2] = Some((0x200, 2));
        g1.an0_rx[2] = Some((0x100, 2));
        g0.an0_rx[3] = Some((0x200, 3));
        g1.an0_rx[3] = Some((0x100, 3));
        g0.an0_rx[5] = Some((0x300, 5));
        g2.an0_rx[5] = Some((0x100, 5));

        g0.add_dlcmd_fault(1, DLCMD_INITPHY);
        g0.rxcal_done[2] = false;
        g0.hs_fault_remaining[3] = 20;
        g1.hs_fault_remaining[3] = 20;
        g0.hs_fault_remaining[5] = 20;
        g2.hs_fault_remaining[5] = 20;

        let mut devs = [g0, g1, g2];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert_eq!(devs[0].exhausted_mask, (1 << 1) | (1 << 3) | (1 << 5));
        assert_eq!(devs[0].fail_once_mask & (1 << 2), 0);
        assert_eq!(devs[1].exhausted_mask, 1 << 3);
        assert_eq!(devs[2].exhausted_mask, 1 << 5);
        assert_eq!(devs[0].links[3].remote_gpu_id, 0);
        assert_eq!(devs[1].links[3].remote_gpu_id, 0);
        assert_eq!(devs[0].last_peer_gpu[1], 0);
        assert_eq!(devs[0].last_peer_gpu[2], 0);
        assert_eq!(devs[0].last_peer_gpu[3], 0x200);
        assert_eq!(devs[1].last_peer_gpu[3], 0x100);
        assert_eq!(devs[0].last_peer_gpu[5], 0x300);

        let phy1_before = devs[0].initphy_count[1];

        // Simulate resetting ONLY GPU 1 on mock devices via the test-only helper
        // (invoking production `clear_peer_link_failures` without touching GPU 0 or
        // GPU 2 manually; real `LiveEnginePool::deactivate_gpu` and in-place
        // `LiveEnginePool::activate` teardown are verified in `rmapi_engine::tests`)
        // and recover hardware.
        simulate_single_gpu_reset_for_reprobe(&mut devs, 0x200);
        devs[1].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
        devs[1].safe_requested_mask = 0;
        devs[0].dlcmd_fault_len = 0;
        devs[0].rxcal_done[2] = true;
        devs[0].hs_fault_remaining[3] = 0;
        devs[1].hs_fault_remaining[3] = 0;
        devs[0].hs_fault_remaining[5] = 0;
        devs[2].hs_fault_remaining[5] = 0;

        // GPU 0's L3 (known peer GPU 1) was un-quarantined; L1 (local-only INITPHY on
        // GPU 0) and L5 (known peer GPU 2, untouched) MUST stay quarantined.
        assert_eq!(devs[0].exhausted_mask, (1 << 1) | (1 << 5));
        assert_eq!(devs[1].exhausted_mask, 0);
        assert_eq!(devs[2].exhausted_mask, 1 << 5);

        let hs5_before = devs[0].hs_starts[5];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});

        assert!(
            devs[0].links[3].active && devs[1].links[3].active,
            "single-GPU reset must recover mutually quarantined link 3 to ACTIVE"
        );
        assert!(
            devs[0].links[2].active && devs[1].links[2].active,
            "unknown-peer RXCAL link 2 (never quarantined) must recover to ACTIVE"
        );
        assert_eq!(devs[0].fail_once_mask & ((1 << 2) | (1 << 3)), 0);
        assert_eq!(devs[1].fail_once_mask & ((1 << 2) | (1 << 3)), 0);
        // Local-stage L1 on GPU 0 and unrelated GPU 0 <-> GPU 2 L5 must remain quarantined.
        assert!(!devs[0].links[1].active && !devs[1].links[1].active);
        assert_eq!(devs[0].initphy_count[1], phy1_before);
        assert!(!devs[0].links[5].active && !devs[2].links[5].active);
        assert_eq!(devs[0].hs_starts[5], hs5_before);
        assert_eq!(devs[2].hs_starts[5], hs5_before);
    }

    #[test]
    fn known_peer_rxcal_failure_quarantines_and_clears_on_peer_reset() {
        // Once a peer has been reciprocally discovered (`last_peer_gpu != 0`),
        // repeated RXCAL failures on that link DO count toward quarantine, and resetting
        // either endpoint clears the quarantine so the pair recovers.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        g0.an0_rx[3] = Some((0x200, 3));
        g1.an0_rx[3] = Some((0x100, 3));
        g0.hs_fault_remaining[3] = 3; // Fails HS on Probe 1 after reciprocal discovery.

        let mut devs = [g0, g1];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].last_peer_gpu[3], 0x200);
        assert_eq!(devs[0].fail_once_mask, 1 << 3);
        assert_eq!(devs[0].exhausted_mask, 0);

        // Next probe: link dropped back to INIT and RXCAL times out with known peer 0x200.
        devs[0].state[3] = LINK_STATE_INIT;
        devs[0].safe_requested_mask &= !(1 << 3);
        devs[0].rxcal_done[3] = false;
        devs[0].hs_fault_remaining[3] = 0;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].exhausted_mask, 1 << 3);

        // Resetting peer GPU 1 clears GPU 0's known-peer quarantine on L3.
        simulate_single_gpu_reset_for_reprobe(&mut devs, 0x200);
        devs[1].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
        devs[1].safe_requested_mask = 0;
        devs[0].rxcal_done[3] = true;
        assert_eq!(devs[0].exhausted_mask, 0);

        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[3].active && devs[1].links[3].active);
    }

    #[test]
    fn quarantined_links_do_not_retry_without_gpu_reset() {
        // Both endpoints fail HS twice and become quarantined; even if hardware later
        // recovers and a new third GPU probes online, no GPU reset occurred so the
        // quarantined pair must NOT retry on Probes 3 and 4.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        let mut g2 = MockTrainGpu::new(0x300);
        g2.ready = false;

        g0.an0_rx[0] = Some((0x200, 0));
        g1.an0_rx[0] = Some((0x100, 0));
        g0.an0_rx[3] = Some((0x200, 3));
        g1.an0_rx[3] = Some((0x100, 3));
        g0.hs_fault_remaining[3] = 20;
        g1.hs_fault_remaining[3] = 20;

        let mut devs = [g0, g1, g2];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].exhausted_mask, 1 << 3);
        assert_eq!(devs[1].exhausted_mask, 1 << 3);
        assert_eq!(devs[0].hs_starts[3], 6);
        assert_eq!(devs[1].hs_starts[3], 6);

        // Hardware recovers without any GPU reset; GPU 2 arrives on Probe 3 on link 4.
        devs[0].hs_fault_remaining[3] = 0;
        devs[1].hs_fault_remaining[3] = 0;
        devs[2].ready = true;
        devs[0].an0_rx[4] = Some((0x300, 4));
        devs[2].an0_rx[4] = Some((0x100, 4));

        let mut warns = 0u32;
        train_gv100_nvlink_devices(
            &mut devs,
            |_| {},
            |_, _, _, _| warns += 1,
            |_, _, _, _, _, _| {},
        );
        train_gv100_nvlink_devices(
            &mut devs,
            |_| {},
            |_, _, _, _| warns += 1,
            |_, _, _, _, _, _| {},
        );

        assert!(devs[0].links[4].active && devs[2].links[4].active);
        assert!(!devs[0].links[3].active && !devs[1].links[3].active);
        assert_eq!(devs[0].hs_starts[3], 6);
        assert_eq!(devs[1].hs_starts[3], 6);
        assert_eq!(devs[0].exhausted_mask, 1 << 3);
        assert_eq!(devs[1].exhausted_mask, 1 << 3);
        assert_eq!(warns, 0);
    }

    #[test]
    fn unknown_peer_rxcal_timeouts_do_not_quarantine_before_peer_probes() {
        // GPU 0 + GPU 2 probe while GPU 1 (peer of GPU 0's L4) has not probed yet.
        // Repeated RXCAL timeouts on L4 while its peer is unknown (`last_peer_gpu == 0`)
        // must NOT quarantine L4; once GPU 1 probes and RXCAL succeeds, L4 trains ACTIVE.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        let mut g2 = MockTrainGpu::new(0x300);
        g1.ready = false;

        g0.an0_rx[0] = Some((0x300, 0));
        g2.an0_rx[0] = Some((0x100, 0));
        g0.rxcal_done[4] = false;

        let mut devs = [g0, g1, g2];
        let mut quarantined = 0u32;
        for _ in 0..2 {
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |_, _, stage, _| {
                    if stage == STAGE_LINK_QUARANTINED {
                        quarantined += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
        }
        assert_eq!(quarantined, 0);
        assert_eq!(devs[0].fail_once_mask & (1 << 4), 0);
        assert_eq!(devs[0].exhausted_mask & (1 << 4), 0);

        // GPU 1 comes online on Probe 3 -> L4 must train cleanly to ACTIVE.
        devs[1].ready = true;
        devs[0].rxcal_done[4] = true;
        devs[0].an0_rx[4] = Some((0x200, 4));
        devs[1].an0_rx[4] = Some((0x100, 4));
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(
            devs[0].links[4].active && devs[1].links[4].active,
            "L4 after unknown-peer RXCAL timeouts must train ACTIVE once peer probes"
        );
        assert_eq!(devs[0].fail_once_mask & (1 << 4), 0);
        assert_eq!(devs[0].exhausted_mask & (1 << 4), 0);
    }

    #[test]
    fn unknown_peer_initlaneenable_faults_do_not_quarantine_before_peer_probes() {
        // Repeated INITLANEENABLE faults on L4 while its peer GPU 1 has not probed yet
        // (`last_peer_gpu == 0`) must NOT quarantine L4; once GPU 1 probes, L4 trains ACTIVE.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        let mut g2 = MockTrainGpu::new(0x300);
        g1.ready = false;

        g0.an0_rx[0] = Some((0x300, 0));
        g2.an0_rx[0] = Some((0x100, 0));
        g0.add_dlcmd_fault(4, DLCMD_INITLANEENABLE);

        let mut devs = [g0, g1, g2];
        let mut quarantined = 0u32;
        for _ in 0..2 {
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |_, _, stage, _| {
                    if stage == STAGE_LINK_QUARANTINED {
                        quarantined += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
        }
        assert_eq!(quarantined, 0);
        assert_eq!(devs[0].fail_once_mask & (1 << 4), 0);
        assert_eq!(devs[0].exhausted_mask & (1 << 4), 0);

        devs[1].ready = true;
        devs[0].dlcmd_fault_len = 0;
        devs[0].an0_rx[4] = Some((0x200, 4));
        devs[1].an0_rx[4] = Some((0x100, 4));
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(
            devs[0].links[4].active && devs[1].links[4].active,
            "L4 after unknown-peer INITLANEENABLE faults must train ACTIVE once peer probes"
        );
        assert_eq!(devs[0].fail_once_mask & (1 << 4), 0);
        assert_eq!(devs[0].exhausted_mask & (1 << 4), 0);
    }

    #[test]
    fn unknown_peer_initdlpl_faults_do_not_quarantine_before_peer_probes() {
        // Repeated INITDLPL faults on L4 while its peer GPU 1 has not probed yet
        // (`last_peer_gpu == 0`) must NOT quarantine L4; once GPU 1 probes, L4 trains ACTIVE.
        let mut g0 = MockTrainGpu::new(0x100);
        let mut g1 = MockTrainGpu::new(0x200);
        let mut g2 = MockTrainGpu::new(0x300);
        g1.ready = false;

        g0.an0_rx[0] = Some((0x300, 0));
        g2.an0_rx[0] = Some((0x100, 0));
        g0.add_dlcmd_fault(4, DLCMD_INITDLPL);

        let mut devs = [g0, g1, g2];
        let mut quarantined = 0u32;
        for _ in 0..2 {
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |_, _, stage, _| {
                    if stage == STAGE_LINK_QUARANTINED {
                        quarantined += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
        }
        assert_eq!(quarantined, 0);
        assert_eq!(devs[0].fail_once_mask & (1 << 4), 0);
        assert_eq!(devs[0].exhausted_mask & (1 << 4), 0);

        devs[1].ready = true;
        devs[0].dlcmd_fault_len = 0;
        devs[0].an0_rx[4] = Some((0x200, 4));
        devs[1].an0_rx[4] = Some((0x100, 4));
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(
            devs[0].links[4].active && devs[1].links[4].active,
            "L4 after unknown-peer INITDLPL faults must train ACTIVE once peer probes"
        );
        assert_eq!(devs[0].fail_once_mask & (1 << 4), 0);
        assert_eq!(devs[0].exhausted_mask & (1 << 4), 0);
    }

    #[test]
    fn unrelated_gpu_reset_does_not_unquarantine_local_stage_failure() {
        // GPU A (0x100) has local-only Stage-1a quarantines on L4 (INITPHY) and L5 (REFCLK)
        // with `last_peer_gpu == 0`. Repeatedly resetting and re-probing unrelated GPU B
        // (0x200) must NOT clear GPU A's local-stage quarantine or allow L4/L5 to retry.
        let mut g_a = MockTrainGpu::new(0x100);
        let mut g_b = MockTrainGpu::new(0x200);
        let mut g_c = MockTrainGpu::new(0x300);

        g_a.an0_rx[0] = Some((0x200, 0));
        g_b.an0_rx[0] = Some((0x100, 0));
        g_a.an0_rx[4] = Some((0x300, 4));
        g_c.an0_rx[4] = Some((0x100, 4));
        g_a.an0_rx[5] = Some((0x300, 5));
        g_c.an0_rx[5] = Some((0x100, 5));

        g_a.add_dlcmd_fault(4, DLCMD_INITPHY);
        g_a.refclk_busy_mask = 1 << 5;

        let mut devs = [g_a, g_b, g_c];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].exhausted_mask, (1 << 4) | (1 << 5));
        assert_eq!(devs[0].last_peer_gpu[4], 0);
        assert_eq!(devs[0].last_peer_gpu[5], 0);
        let phy4_before = devs[0].initphy_count[4];
        let refclk5_before = devs[0].refclk_switch_count[5];

        // Clear the underlying faults on GPU A so any spurious un-quarantine would retry.
        devs[0].dlcmd_fault_len = 0;
        devs[0].refclk_busy_mask = 0;

        // Repeatedly reset and re-probe unrelated GPU B (0x200).
        for _ in 0..2 {
            simulate_single_gpu_reset_for_reprobe(&mut devs, 0x200);
            devs[1].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
            devs[1].safe_requested_mask = 0;
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(devs[0].links[0].active && devs[1].links[0].active);
            assert_eq!(
                devs[0].exhausted_mask,
                (1 << 4) | (1 << 5),
                "resetting unrelated GPU B must not clear GPU A's local-stage quarantine"
            );
            assert_eq!(devs[0].initphy_count[4], phy4_before);
            assert_eq!(devs[0].refclk_switch_count[5], refclk5_before);
            assert!(!devs[0].links[4].active && !devs[0].links[5].active);
        }

        // Only resetting GPU A itself clears its local-stage quarantine and lets L4/L5 train.
        simulate_single_gpu_reset_for_reprobe(&mut devs, 0x100);
        devs[0].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
        devs[0].safe_requested_mask = 0;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[4].active && devs[2].links[4].active);
        assert!(devs[0].links[5].active && devs[2].links[5].active);
        assert_eq!(devs[0].exhausted_mask, 0);
    }

    #[test]
    fn peer_only_hs_failure_quarantines_both_ends_and_either_reset_recovers() {
        for &reset_gid in &[0x100u32, 0x200u32] {
            // Only GPU B (0x200) fails HS twice on link 3 while GPU A (0x100) succeeds HS.
            // Both A and B must be quarantined after Probe 2; on Probe 3 (new GPU C probes),
            // A must neither send SAFE nor write AN0 for link 3; resetting either A or B
            // un-quarantines both ends and recovers link 3 to ACTIVE.
            let mut g_a = MockTrainGpu::new(0x100);
            let mut g_b = MockTrainGpu::new(0x200);
            let mut g_c = MockTrainGpu::new(0x300);
            g_c.ready = false;

            g_a.an0_rx[0] = Some((0x200, 0));
            g_b.an0_rx[0] = Some((0x100, 0));
            g_a.an0_rx[3] = Some((0x200, 3));
            g_b.an0_rx[3] = Some((0x100, 3));
            g_b.hs_fault_remaining[3] = 20;

            let mut devs = [g_a, g_b, g_c];
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert_eq!(devs[0].fail_once_mask, 1 << 3);
            assert_eq!(devs[1].fail_once_mask, 1 << 3);
            assert_eq!(devs[0].exhausted_mask, 0);
            assert_eq!(devs[1].exhausted_mask, 0);

            let mut q_events = [(0u32, 0u32, 0u32); 4];
            let mut q_len = 0usize;
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |gid, link, stage, raw| {
                    if stage == STAGE_LINK_QUARANTINED && q_len < q_events.len() {
                        q_events[q_len] = (gid, link, raw);
                        q_len += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
            assert_eq!(devs[0].exhausted_mask, 1 << 3);
            assert_eq!(devs[1].exhausted_mask, 1 << 3);
            assert_eq!(q_len, 2);
            assert!(q_events[..q_len].contains(&(0x100, 3, STAGE_SUBLINK_HS)));
            assert!(q_events[..q_len].contains(&(0x200, 3, STAGE_SUBLINK_HS)));

            // Probe 3: GPU C arrives on L4 and B's HS fault clears; quarantined A.L3 must
            // neither issue SAFE nor write AN0.
            devs[1].hs_fault_remaining[3] = 0;
            devs[2].ready = true;
            devs[0].an0_rx[4] = Some((0x300, 4));
            devs[2].an0_rx[4] = Some((0x100, 4));
            let safe_a_before = devs[0].safe_req_count[3];
            let an0_a_before = devs[0].an0_tx_count[3];
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(devs[0].links[4].active && devs[2].links[4].active);
            assert!(!devs[0].links[3].active && !devs[1].links[3].active);
            assert_eq!(devs[0].safe_req_count[3], safe_a_before);
            assert_eq!(devs[0].an0_tx_count[3], an0_a_before);

            // Resetting either A or B clears both ends' quarantine and recovers L3 to ACTIVE.
            simulate_single_gpu_reset_for_reprobe(&mut devs, reset_gid);
            let idx = if reset_gid == 0x100 { 0 } else { 1 };
            devs[idx].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
            devs[idx].safe_requested_mask = 0;
            assert_eq!(devs[0].exhausted_mask, 0);
            assert_eq!(devs[1].exhausted_mask, 0);

            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(
                devs[0].links[3].active && devs[1].links[3].active,
                "resetting GPU 0x{reset_gid:x} must recover both ends after peer-only HS quarantine"
            );
        }
    }

    #[test]
    fn peer_only_active_timeout_quarantines_both_ends_and_either_reset_recovers() {
        for &reset_gid in &[0x100u32, 0x200u32] {
            // Only GPU B (0x200) times out reaching ACTIVE on link 3 while GPU A reaches ACTIVE.
            let mut g_a = MockTrainGpu::new(0x100);
            let mut g_b = MockTrainGpu::new(0x200);
            let mut g_c = MockTrainGpu::new(0x300);
            g_c.ready = false;

            g_a.an0_rx[0] = Some((0x200, 0));
            g_b.an0_rx[0] = Some((0x100, 0));
            g_a.an0_rx[3] = Some((0x200, 3));
            g_b.an0_rx[3] = Some((0x100, 3));
            g_b.active_timeout_mask = 1 << 3;

            let mut devs = [g_a, g_b, g_c];
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert_eq!(devs[0].fail_once_mask, 1 << 3);
            assert_eq!(devs[1].fail_once_mask, 1 << 3);

            let mut q_events = [(0u32, 0u32, 0u32); 4];
            let mut q_len = 0usize;
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |gid, link, stage, raw| {
                    if stage == STAGE_LINK_QUARANTINED && q_len < q_events.len() {
                        q_events[q_len] = (gid, link, raw);
                        q_len += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
            assert_eq!(devs[0].exhausted_mask, 1 << 3);
            assert_eq!(devs[1].exhausted_mask, 1 << 3);
            assert_eq!(q_len, 2);
            assert!(q_events[..q_len].contains(&(0x100, 3, STAGE_ACTIVE_TIMEOUT)));
            assert!(q_events[..q_len].contains(&(0x200, 3, STAGE_ACTIVE_TIMEOUT)));

            // Probe 3: GPU C arrives on L4 and B's timeout clears; A.L3 (which was left in
            // HW ACTIVE after drop) must NOT send ACTIVE->SAFE or write AN0.
            devs[1].active_timeout_mask = 0;
            devs[2].ready = true;
            devs[0].an0_rx[4] = Some((0x300, 4));
            devs[2].an0_rx[4] = Some((0x100, 4));
            let safe_a_before = devs[0].safe_req_count[3];
            let an0_a_before = devs[0].an0_tx_count[3];
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(devs[0].links[4].active && devs[2].links[4].active);
            assert!(!devs[0].links[3].active && !devs[1].links[3].active);
            assert_eq!(devs[0].safe_req_count[3], safe_a_before);
            assert_eq!(devs[0].an0_tx_count[3], an0_a_before);

            simulate_single_gpu_reset_for_reprobe(&mut devs, reset_gid);
            let idx = if reset_gid == 0x100 { 0 } else { 1 };
            devs[idx].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
            devs[idx].safe_requested_mask = 0;
            assert_eq!(devs[0].exhausted_mask, 0);
            assert_eq!(devs[1].exhausted_mask, 0);

            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(
                devs[0].links[3].active && devs[1].links[3].active,
                "resetting GPU 0x{reset_gid:x} must recover both ends after peer-only ACTIVE_TIMEOUT"
            );
        }
    }

    #[test]
    fn peer_only_sublink_verify_failure_quarantines_both_ends_and_either_reset_recovers() {
        for &reset_gid in &[0x100u32, 0x200u32] {
            // Only GPU B (0x200) reports non-HS TX SLSM on link 3 while GPU A reports HS.
            let mut g_a = MockTrainGpu::new(0x100);
            let mut g_b = MockTrainGpu::new(0x200);
            let mut g_c = MockTrainGpu::new(0x300);
            g_c.ready = false;

            g_a.an0_rx[0] = Some((0x200, 0));
            g_b.an0_rx[0] = Some((0x100, 0));
            g_a.an0_rx[3] = Some((0x200, 3));
            g_b.an0_rx[3] = Some((0x100, 3));
            g_b.tx_slsm[3] = 0x05;

            let mut devs = [g_a, g_b, g_c];
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert_eq!(devs[0].fail_once_mask, 1 << 3);
            assert_eq!(devs[1].fail_once_mask, 1 << 3);

            let mut q_events = [(0u32, 0u32, 0u32); 4];
            let mut q_len = 0usize;
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |gid, link, stage, raw| {
                    if stage == STAGE_LINK_QUARANTINED && q_len < q_events.len() {
                        q_events[q_len] = (gid, link, raw);
                        q_len += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
            assert_eq!(devs[0].exhausted_mask, 1 << 3);
            assert_eq!(devs[1].exhausted_mask, 1 << 3);
            assert_eq!(q_len, 2);
            assert!(q_events[..q_len].contains(&(0x100, 3, STAGE_SUBLINK_VERIFY)));
            assert!(q_events[..q_len].contains(&(0x200, 3, STAGE_SUBLINK_VERIFY)));

            // Probe 3: GPU C arrives on L4 and B's SLSM recovers; quarantined A.L3 must
            // neither issue SAFE nor write AN0.
            devs[1].tx_slsm[3] = SUBLINK_STATE_HS;
            devs[2].ready = true;
            devs[0].an0_rx[4] = Some((0x300, 4));
            devs[2].an0_rx[4] = Some((0x100, 4));
            let safe_a_before = devs[0].safe_req_count[3];
            let an0_a_before = devs[0].an0_tx_count[3];
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(devs[0].links[4].active && devs[2].links[4].active);
            assert!(!devs[0].links[3].active && !devs[1].links[3].active);
            assert_eq!(devs[0].safe_req_count[3], safe_a_before);
            assert_eq!(devs[0].an0_tx_count[3], an0_a_before);

            simulate_single_gpu_reset_for_reprobe(&mut devs, reset_gid);
            let idx = if reset_gid == 0x100 { 0 } else { 1 };
            devs[idx].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
            devs[idx].safe_requested_mask = 0;
            assert_eq!(devs[0].exhausted_mask, 0);
            assert_eq!(devs[1].exhausted_mask, 0);

            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(
                devs[0].links[3].active && devs[1].links[3].active,
                "resetting GPU 0x{reset_gid:x} must recover both ends after peer-only SUBLINK_VERIFY"
            );
        }
    }

    #[test]
    fn alternating_endpoint_failures_quarantine_after_two_probes() {
        // Probe 1: only A fails HS; Probe 2: only B fails HS. Both ends must be quarantined
        // after Probe 2, with NO 3rd training attempt on Probe 3.
        let mut g_a = MockTrainGpu::new(0x100);
        let mut g_b = MockTrainGpu::new(0x200);
        let mut g_c = MockTrainGpu::new(0x300);
        g_c.ready = false;

        g_a.an0_rx[0] = Some((0x200, 0));
        g_b.an0_rx[0] = Some((0x100, 0));
        g_a.an0_rx[3] = Some((0x200, 3));
        g_b.an0_rx[3] = Some((0x100, 3));
        g_a.hs_fault_remaining[3] = 3;

        let mut devs = [g_a, g_b, g_c];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].fail_once_mask, 1 << 3);
        assert_eq!(devs[1].fail_once_mask, 1 << 3);
        assert_eq!(devs[0].exhausted_mask, 0);
        assert_eq!(devs[1].exhausted_mask, 0);

        // Probe 2: A is healthy, only B fails HS.
        devs[0].hs_fault_remaining[3] = 0;
        devs[1].hs_fault_remaining[3] = 3;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert_eq!(devs[0].exhausted_mask, 1 << 3);
        assert_eq!(devs[1].exhausted_mask, 1 << 3);

        // Probe 3: both healthy and GPU C probes online -> NO 3rd training attempt on L3.
        devs[1].hs_fault_remaining[3] = 0;
        devs[2].ready = true;
        devs[0].an0_rx[4] = Some((0x300, 4));
        devs[2].an0_rx[4] = Some((0x100, 4));
        let hs_a_before = devs[0].hs_starts[3];
        let hs_b_before = devs[1].hs_starts[3];
        let safe_a_before = devs[0].safe_req_count[3];
        let an0_a_before = devs[0].an0_tx_count[3];
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[4].active && devs[2].links[4].active);
        assert!(!devs[0].links[3].active && !devs[1].links[3].active);
        assert_eq!(devs[0].hs_starts[3], hs_a_before);
        assert_eq!(devs[1].hs_starts[3], hs_b_before);
        assert_eq!(devs[0].safe_req_count[3], safe_a_before);
        assert_eq!(devs[0].an0_tx_count[3], an0_a_before);
    }

    #[test]
    fn asymmetric_prior_failure_pair_drop_quarantines_both_ends_and_stops_peer_an0() {
        for &hs_fail_idx in &[0usize, 1usize] {
            // Probe 1: A.L5 hits a local Stage 1a REFCLK timeout (A.fail_once_mask |= 1<<5),
            // while B.L5 reaches SWCFG with zero failures (no reciprocal discovery).
            // Probe 2: A.L5 REFCLK recovers, A.L5 <-> B.L5 reciprocally discover each other,
            // and HS fails on the pair. A reaches its 2nd failure and is quarantined; B MUST
            // be quarantined together with A (one quarantine warning each), so on Probe 3
            // B.L5 no longer writes AN0.
            let mut g_a = MockTrainGpu::new(0x100);
            let mut g_b = MockTrainGpu::new(0x200);
            let mut g_c = MockTrainGpu::new(0x300);
            g_c.ready = false;

            g_a.an0_rx[0] = Some((0x200, 0));
            g_b.an0_rx[0] = Some((0x100, 0));
            g_a.an0_rx[5] = Some((0x200, 5));
            g_b.an0_rx[5] = Some((0x100, 5));
            g_a.refclk_busy_mask = 1 << 5;

            let mut devs = [g_a, g_b, g_c];
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(devs[0].links[0].active && devs[1].links[0].active);
            assert_eq!(devs[0].fail_once_mask, 1 << 5);
            assert_eq!(devs[0].exhausted_mask, 0);
            assert_eq!(devs[1].fail_once_mask, 0);
            assert_eq!(devs[1].exhausted_mask, 0);
            assert_eq!(devs[1].state[5], LINK_STATE_SWCFG);

            // Probe 2: A.L5 REFCLK clears, pair reciprocally confirms, then HS fails.
            devs[0].refclk_busy_mask = 0;
            devs[hs_fail_idx].hs_fault_remaining[5] = 20;
            let mut q_events = [(0u32, 0u32, 0u32); 4];
            let mut q_len = 0usize;
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |gid, link, stage, raw| {
                    if stage == STAGE_LINK_QUARANTINED && q_len < q_events.len() {
                        q_events[q_len] = (gid, link, raw);
                        q_len += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
            assert_eq!(devs[0].exhausted_mask, 1 << 5);
            assert_eq!(
                devs[1].exhausted_mask,
                1 << 5,
                "peer B.L5 must be quarantined together with A.L5 on dropped pair (hs_fail_idx={hs_fail_idx})"
            );
            assert_eq!(q_len, 2);
            assert!(q_events[..q_len].contains(&(0x100, 5, STAGE_SUBLINK_HS)));
            assert!(q_events[..q_len].contains(&(0x200, 5, STAGE_SUBLINK_HS)));

            // Probe 3: HS fault clears and GPU C probes online on L2. Neither A.L5 nor B.L5
            // may write AN0 or issue SAFE, and no duplicate quarantine warning may fire.
            devs[hs_fail_idx].hs_fault_remaining[5] = 0;
            devs[2].ready = true;
            devs[0].an0_rx[2] = Some((0x300, 2));
            devs[2].an0_rx[2] = Some((0x100, 2));
            let an0_a_before = devs[0].an0_tx_count[5];
            let an0_b_before = devs[1].an0_tx_count[5];
            let safe_a_before = devs[0].safe_req_count[5];
            let safe_b_before = devs[1].safe_req_count[5];
            let mut q3_len = 0usize;
            train_gv100_nvlink_devices(
                &mut devs,
                |_| {},
                |_, _, stage, _| {
                    if stage == STAGE_LINK_QUARANTINED {
                        q3_len += 1;
                    }
                },
                |_, _, _, _, _, _| {},
            );
            assert!(devs[0].links[2].active && devs[2].links[2].active);
            assert!(!devs[0].links[5].active && !devs[1].links[5].active);
            assert_eq!(devs[0].an0_tx_count[5], an0_a_before);
            assert_eq!(devs[1].an0_tx_count[5], an0_b_before);
            assert_eq!(devs[0].safe_req_count[5], safe_a_before);
            assert_eq!(devs[1].safe_req_count[5], safe_b_before);
            assert_eq!(q3_len, 0);
        }
    }

    #[test]
    fn asymmetric_pair_quarantine_recovers_after_resetting_either_endpoint() {
        for &reset_gid in &[0x100u32, 0x200u32] {
            let mut g_a = MockTrainGpu::new(0x100);
            let mut g_b = MockTrainGpu::new(0x200);

            g_a.an0_rx[0] = Some((0x200, 0));
            g_b.an0_rx[0] = Some((0x100, 0));
            g_a.an0_rx[5] = Some((0x200, 5));
            g_b.an0_rx[5] = Some((0x100, 5));
            g_a.refclk_busy_mask = 1 << 5;

            let mut devs = [g_a, g_b];
            // Probe 1: A.L5 REFCLK timeout; B.L5 reaches SWCFG with 0 failures.
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert_eq!(devs[0].fail_once_mask, 1 << 5);
            assert_eq!(devs[1].fail_once_mask, 0);

            // Probe 2: A.L5 REFCLK clears, pair discovers, HS fails -> both ends quarantined.
            devs[0].refclk_busy_mask = 0;
            devs[0].hs_fault_remaining[5] = 20;
            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert_eq!(devs[0].exhausted_mask, 1 << 5);
            assert_eq!(devs[1].exhausted_mask, 1 << 5);

            // Clear fault and reset either GPU A or GPU B: both ends clear and train ACTIVE.
            devs[0].hs_fault_remaining[5] = 0;
            simulate_single_gpu_reset_for_reprobe(&mut devs, reset_gid);
            let idx = if reset_gid == 0x100 { 0 } else { 1 };
            devs[idx].state = [LINK_STATE_INIT; GV100_MAX_LINKS];
            devs[idx].safe_requested_mask = 0;
            assert_eq!(devs[0].fail_once_mask, 0);
            assert_eq!(devs[0].exhausted_mask, 0);
            assert_eq!(devs[1].fail_once_mask, 0);
            assert_eq!(devs[1].exhausted_mask, 0);

            train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
            assert!(
                devs[0].links[5].active && devs[1].links[5].active,
                "resetting GPU 0x{reset_gid:x} must clear asymmetric pair quarantine and recover L5"
            );
        }
    }

    #[test]
    fn first_pair_drop_from_zero_failures_does_not_quarantine_either_endpoint() {
        // Reverse protection: when both endpoints start with 0 failures, a first pair drop
        // must only set fail_once_mask on both sides (neither quarantined) so Probe 2 retries.
        let mut g_a = MockTrainGpu::new(0x100);
        let mut g_b = MockTrainGpu::new(0x200);

        g_a.an0_rx[5] = Some((0x200, 5));
        g_b.an0_rx[5] = Some((0x100, 5));
        g_a.hs_fault_remaining[5] = 20;

        let mut devs = [g_a, g_b];
        let mut q_len = 0usize;
        train_gv100_nvlink_devices(
            &mut devs,
            |_| {},
            |_, _, stage, _| {
                if stage == STAGE_LINK_QUARANTINED {
                    q_len += 1;
                }
            },
            |_, _, _, _, _, _| {},
        );
        assert_eq!(q_len, 0);
        assert_eq!(devs[0].fail_once_mask, 1 << 5);
        assert_eq!(devs[1].fail_once_mask, 1 << 5);
        assert_eq!(devs[0].exhausted_mask, 0);
        assert_eq!(devs[1].exhausted_mask, 0);
        assert!(!devs[0].links[5].active && !devs[1].links[5].active);

        // Probe 2: HS fault clears -> pair retries and reaches ACTIVE.
        devs[0].hs_fault_remaining[5] = 0;
        train_gv100_nvlink_devices(&mut devs, |_| {}, |_, _, _, _| {}, |_, _, _, _, _, _| {});
        assert!(devs[0].links[5].active && devs[1].links[5].active);
        assert_eq!(devs[0].fail_once_mask, 0);
        assert_eq!(devs[1].fail_once_mask, 0);
        assert_eq!(devs[0].exhausted_mask, 0);
        assert_eq!(devs[1].exhausted_mask, 0);
    }
}
