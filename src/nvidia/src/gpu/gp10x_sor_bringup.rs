//! Pascal (GP10x) SOR bring-up for a DisplayPort link from a SOR the GOP never lit, as separate
//! steps (phases 1-5). Nothing here is called by the modeset yet.
//!
//! Evidence tags (static analysis of the stock 580.178.04 module): `[S]` read from the binary,
//! `[R]` read back from a GP106, `[G]` inferred. The phase order comes from the DP spec and the
//! dependencies between the steps (power before clock, clock before TX, the TX ready poll),
//! not from one orchestrator, so the order is `[G]` where a step does not depend on the one
//! before it.
//!
//! - Phase 0 (head ownership and routing, `0x61c008` bits 13:10, the owner bits and the EVT
//!   routing) belongs to the EVO connect path and is not here.
//! - Phase 1: [`sor_power_up`] (`_nv057056rm`), shared with the TMDS takeover path.
//! - Phase 2: [`clock_and_link_rate`] (`_nv025916rm`, DP branch).
//! - Phases 3 and 3b: [`pad_defaults`] (`_nv025941rm` `param_5 = 1`, `param_6 = 0`): the SOR
//!   DP PLL `0x61c014` (`REG_PDISP_SOR0_PLL2`) configured with its reset asserted, the default
//!   drive nibbles, `0x61c1b8` bit 27, `0x61c038` cleared.
//! - Phase 4: [`tx_enable`] (`_nv025941rm` `param_6 = 1`, `param_7 = 0`; `_nv057078rm`): the
//!   board's TX fields, the DP PLL enable commit and lock wait, the TX ready gate.
//! - Phase 5: [`lane_mask_and_linkctl`] (`_nv057140rm`, `_nv056780rm`).

use crate::gpu::bar0_poll::{is_pri_fault_word, poll_until_checked};
use crate::gpu::dp_link_train::{lanes_mask, LinkRate};
use crate::gpu::evo_v0205::{
    REG_PDISP_CLK_REM_SOR0, REG_PDISP_SOR0_PLL0, REG_PDISP_SOR0_PLL2, REG_PDISP_SOR0_PWR,
};
use crate::gpu::registers::{rmw32 as rmw, RegisterIo};
use crate::rmapi::status::{INVALID_ARGUMENT, NOT_SUPPORTED, RESOURCE_LOST};
use nv_rs_abi::NvStatus;

/// SOR register block stride `[S]`.
pub const SOR_STRIDE: u32 = 0x800;
/// Sublink stride of the per-(SOR, sublink) registers (LINKCTL `0x61c10c`, TX status
/// `0x61c144`) `[S]`.
pub const SUBLINK_STRIDE: u32 = 0x80;

/// A bounded register poll: `iters` reads, `step_us` between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Poll {
    pub iters: u32,
    pub step_us: u32,
}

/// `INVALID_ARGUMENT` unless `sor < 8` and `sublink` is 0 or 1.
pub const fn check_indices(sor: u32, sublink: u32) -> Result<(), NvStatus> {
    if sor < 8 && sublink <= 1 {
        Ok(())
    } else {
        Err(INVALID_ARGUMENT)
    }
}

/// `soff` of `sor`.
pub const fn soff(sor: u32) -> u32 {
    sor * SOR_STRIDE
}

/// Offset of (`sor`, `sublink`) in the sublink-indexed registers:
/// `(sor * 0x10 + sublink) * 0x80` `[S]`.
pub const fn sublink_off(sor: u32, sublink: u32) -> u32 {
    (sor * 0x10 + sublink) * SUBLINK_STRIDE
}

// Phase 1: SOR power-up (`_nv057056rm`) `[S]`.

/// Pad sequencer instruction RAM, `+ soff + i * 4`; power-up writes words 0 and 8 `[S]`.
pub const SOR_SEQ_INST: u32 = 0x0061_c040;
const PWR_SEQ_INST0: u32 = 0x8000;
const PWR_SEQ_INST8: u32 = 0x0002_8000;
/// Pad control, `+ soff`: power-up sets byte 1 to `0x88` and clears bit 30 `[S]`.
pub const SOR_PAD_CTL: u32 = 0x0061_c030;
const PAD_CTL_KEEP: u32 = 0xbfff_000f;
const PAD_CTL_POWER_UP: u32 = 0x8800;
/// `REG_PDISP_SOR0_PWR`: bit 31 trigger (self-clearing), bit 0 on, bit 16 cleared `[S]`.
const PWR_TRIGGER: u32 = 0x8000_0000;
const PWR_ON: u32 = 1 << 0;
const PWR_CLEAR: u32 = 1 << 16;

/// A read that refuses a bus-loss or PRI-error word (`RESOURCE_LOST`).
pub(crate) fn read_unfaulted<R: RegisterIo + ?Sized>(
    regs: &mut R,
    reg: u32,
) -> Result<u32, NvStatus> {
    match regs.read32(reg)? {
        v if is_pri_fault_word(v) => Err(RESOURCE_LOST),
        v => Ok(v),
    }
}

/// A read-modify-write that never composes a write from a faulted read-back.
fn rmw_unfaulted<R: RegisterIo + ?Sized>(
    regs: &mut R,
    reg: u32,
    clear: u32,
    set: u32,
) -> Result<(), NvStatus> {
    let cur = read_unfaulted(regs, reg)?;
    regs.write32(reg, (cur & !clear) | set)
}

/// Phase 1: powers `sor` up and waits for the trigger bit of `0x61c004` to clear. A bus-loss
/// or PRI-error read-back ends the wait with `RESOURCE_LOST`, a trigger that stays set with
/// `TIMEOUT`.
pub fn sor_power_up<R, D>(regs: &mut R, sor: u32, poll: Poll, delay: D) -> Result<(), NvStatus>
where
    R: RegisterIo + ?Sized,
    D: FnMut(u32),
{
    check_indices(sor, 0)?;
    let s = soff(sor);
    regs.write32(SOR_SEQ_INST + s, PWR_SEQ_INST0)?;
    regs.write32(SOR_SEQ_INST + s + 8 * 4, PWR_SEQ_INST8)?;
    rmw_unfaulted(regs, SOR_PAD_CTL + s, !PAD_CTL_KEEP, PAD_CTL_POWER_UP)?;
    rmw_unfaulted(
        regs,
        REG_PDISP_SOR0_PWR + s,
        PWR_CLEAR,
        PWR_TRIGGER | PWR_ON,
    )?;
    poll_until_checked(
        poll.iters,
        poll.step_us,
        || read_unfaulted(regs, REG_PDISP_SOR0_PWR + s),
        |v| v & PWR_TRIGGER == 0,
        delay,
    )
    .map(|_| ())
}

// Phase 2: link clock and rate (`_nv025916rm`, DP branch) `[S]`.

/// `REG_PDISP_CLK_REM_SOR0` bits 17:16: the clock source, 2 for DP `[S]`.
const CLK_SEL_MASK: u32 = 0x0003_0000;
const CLK_SEL_DP: u32 = 0x0002_0000;
/// The link's DPCD bandwidth code (`0x06` / `0x0a` / `0x14` / `0x1e`) in
/// `REG_PDISP_CLK_REM_SOR0 + soff` bits 22:18 `[S]` (`_nv057155rm`, the SOR HAL's link-rate
/// op). `[R]` a GP106 whose GOP trained HBR2 x4 reads `0x03d1_0040` there, field `0x14`.
const CLK_REM_LINK_BW_SHIFT: u32 = 18;
const CLK_REM_LINK_BW_MASK: u32 = 0x1f << CLK_REM_LINK_BW_SHIFT;

/// The DPCD bandwidth code of the running link from a `REG_PDISP_CLK_REM_SOR0 + soff`
/// readback (bits 22:18). The link-rate block at [`LINK_RATE`] reads 0 on a GOP-trained
/// GP106, so it cannot tell the running rate.
pub const fn running_link_bw(clk_rem: u32) -> u8 {
    ((clk_rem & CLK_REM_LINK_BW_MASK) >> CLK_REM_LINK_BW_SHIFT) as u8
}

/// The link rate of `sor` as stock's training sets it (`_nv057155rm`): the DPCD bandwidth
/// code of `rate` into `REG_PDISP_CLK_REM_SOR0 + soff` bits 22:18, written only when it
/// differs from the running code (stock skips the op at an unchanged rate, `_nv026557rm`).
/// `Ok(true)` when it was written.
pub fn set_link_bw<R: RegisterIo + ?Sized>(
    regs: &mut R,
    sor: u32,
    rate: LinkRate,
) -> Result<bool, NvStatus> {
    check_indices(sor, 0)?;
    let reg = REG_PDISP_CLK_REM_SOR0 + soff(sor);
    let cur = regs.read32(reg)?;
    if running_link_bw(cur) == rate.bw_code() {
        return Ok(false);
    }
    let code = u32::from(rate.bw_code()) << CLK_REM_LINK_BW_SHIFT;
    regs.write32(reg, (cur & !CLK_REM_LINK_BW_MASK) | code)?;
    Ok(true)
}

/// Link-rate block, `+ index * 0x100`; the code is bits 4:0 plus the `0xa0` it ORs in `[S]`.
pub const LINK_RATE: u32 = 0x0065_3064;
pub const LINK_RATE_STRIDE: u32 = 0x100;
const LINK_RATE_KEEP: u32 = 0xffff_ffe0;
/// SOR link configuration, `+ soff`: bits 3:0, 0 on the DP branch `[S]`.
pub const SOR_LINK_CFG: u32 = 0x0061_c6e4;
const SOR_LINK_CFG_MASK: u32 = 0xf;

/// `[S]` link-rate code of `_nv025916rm`.
pub const fn rate_code(rate: LinkRate) -> u32 {
    match rate {
        LinkRate::Rbr => 0xa0,
        LinkRate::Hbr => 0xa1,
        LinkRate::Hbr2 => 0xa2,
        LinkRate::Hbr3 => 0xa3,
    }
}

/// Phase 2: the SOR clock to DP, the link-rate code of `rate` in the `0x653064` block
/// `link_clk_index`, the SOR link configuration field to 0. `[G]` whether stock passes the
/// SOR or the head as the block index; the caller decides.
pub fn clock_and_link_rate<R: RegisterIo + ?Sized>(
    regs: &mut R,
    sor: u32,
    link_clk_index: u32,
    rate: LinkRate,
) -> Result<(), NvStatus> {
    check_indices(sor, 0)?;
    let s = soff(sor);
    rmw(regs, REG_PDISP_CLK_REM_SOR0 + s, CLK_SEL_MASK, CLK_SEL_DP)?;
    let reg = LINK_RATE + link_clk_index * LINK_RATE_STRIDE;
    rmw(regs, reg, !LINK_RATE_KEEP, rate_code(rate))?;
    rmw(regs, SOR_LINK_CFG + s, SOR_LINK_CFG_MASK, 0)
}

// Phases 3, 3b and 4: pad, DP PLL and TX (`_nv025941rm`, the path that reads the `obj+0x21c`
// entries).

/// `REG_PDISP_SOR0_PLL0` keeps everything but the three drive nibbles `[S]`.
pub const PADCTL_KEEP: u32 = 0xf0f0_f0ff;
/// Drive-nibble default, 5 / 5 / 3 in bits 27:24 / 19:16 / 11:8 `[S]`.
pub const PADCTL_DEFAULT: u32 = 0x0505_0300;
const PADCTL_FIELD0_SHIFT: u32 = 24;
const PADCTL_FIELD1_SHIFT: u32 = 16;
const PADCTL_FIELD2_SHIFT: u32 = 8;
/// TX control, `+ soff` `[S]`: bit 27 set by both passes, bits 30:28, 27:25 and 23:22 loaded
/// from the board in phase 4, bit 13 the "already on" guard `_nv057078rm` checks.
pub const SOR_TX_CTL: u32 = 0x0061_c1b8;
const TX_CTL_KEEP: u32 = 0x813f_ffff;
const TX_CTL_BIT27: u32 = 1 << 27;
const TX_CTL_ALREADY_ON: u32 = 1 << 13;
/// Per-lane configuration word, `+ soff` `[S]`: 0 in phase 3, a board word in phase 4.
pub const SOR_LANE_CFG: u32 = 0x0061_c038;
/// SOR DP PLL (`REG_PDISP_SOR0_PLL2`) in phase 3b `[S]`: enable (bit 0) and bit 21 cleared,
/// bit 2 and the reset bit 22 set, 5 ms, then bit 3 as well.
const PLL2_PAD_CLEAR: u32 = 0x0020_0001;
const PLL2_PAD_STEP1: u32 = 0x0040_0004;
const PLL2_PAD_STEP2: u32 = 0x0040_000c;
/// SOR DP PLL enable commit of phase 4 `[S]`: keep mask and value, and the alternative stock
/// picks on a caller flag (`_nv025941rm` `param_8`; what the flag means is `[G]`).
const PLL2_TX_KEEP: u32 = 0xffdb_fff3;
const PLL2_TX_ON: u32 = 0x0dc2_0001;
const PLL2_TX_KEEP_ALT: u32 = 0xfffb_fff3;
const PLL2_TX_ON_ALT: u32 = 0x0de2_0001;
/// PLL reset, cleared after the 5 ms lock wait `[S]`.
const PLL2_TX_SETTLE: u32 = 1 << 22;
/// Both DP PLL waits are 5 ms (stock skips them on two object flags, not read) `[S]`.
pub const PLL2_STEP_US: u32 = 5000;
/// TX status of (SOR, sublink), `+ sublink_off`: bit 0 ready `[S]`.
pub const SOR_TX_STATUS: u32 = 0x0061_c144;
const TX_STATUS_READY: u32 = 1 << 0;
/// Delay before the TX ready poll `[S]` (the unit of stock's delay helper is `[G]`).
pub const TX_READY_DELAY_US: u32 = 6;
/// Delay stock takes instead of the poll when the TX is already on `[S]` (same unit caveat).
pub const TX_ALREADY_ON_DELAY_US: u32 = 10;

/// How the phase 4 TX ready gate ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxReady {
    /// `0x61c144` bit 0 came up.
    Ready,
    /// `0x61c1b8` bit 13 was already set: stock logs this and skips the wait, and so does
    /// [`tx_enable`]; the caller logs it.
    AlreadyOn,
}

/// `REG_PDISP_SOR0_PLL0` with the three drive nibbles set, each masked to 4 bits as stock
/// masks it.
pub const fn padctl_value(cur: u32, field0: u32, field1: u32, field2: u32) -> u32 {
    (cur & PADCTL_KEEP)
        | ((field0 & 0xf) << PADCTL_FIELD0_SHIFT)
        | ((field1 & 0xf) << PADCTL_FIELD1_SHIFT)
        | ((field2 & 0xf) << PADCTL_FIELD2_SHIFT)
}

/// The 5 / 5 / 3 default drive nibbles in `0x61c00c` (phase 3; also the link-off
/// value).
pub fn padctl_default<R: RegisterIo + ?Sized>(regs: &mut R, sor: u32) -> Result<(), NvStatus> {
    rmw(
        regs,
        REG_PDISP_SOR0_PLL0 + soff(sor),
        !PADCTL_KEEP,
        PADCTL_DEFAULT,
    )
}

/// Phases 3 and 3b, in stock's order: the SOR DP PLL `0x61c014` configured with its reset
/// asserted (two steps 5 ms apart), the default drive nibbles in `0x61c00c`, bit 27 of
/// `0x61c1b8` with its board fields cleared, `0x61c038` cleared.
pub fn pad_defaults<R, D>(regs: &mut R, sor: u32, mut delay: D) -> Result<(), NvStatus>
where
    R: RegisterIo + ?Sized,
    D: FnMut(u32),
{
    check_indices(sor, 0)?;
    let s = soff(sor);
    let pll2 = REG_PDISP_SOR0_PLL2 + s;
    let base = regs.read32(pll2)? & !PLL2_PAD_CLEAR;
    regs.write32(pll2, base | PLL2_PAD_STEP1)?;
    delay(PLL2_STEP_US);
    regs.write32(pll2, base | PLL2_PAD_STEP2)?;
    padctl_default(regs, sor)?;
    rmw(regs, SOR_TX_CTL + s, !TX_CTL_KEEP, TX_CTL_BIT27)?;
    regs.write32(SOR_LANE_CFG + s, 0)
}

/// The board values phase 4 loads. Stock reads them from its per-output object, filled from
/// the VBIOS: which table field each one is, and the names, are `[G]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxEnable {
    /// `0x61c00c` bits 27:24, 19:16, 11:8 (stock `obj+0x21c`, `+0x21d`, `+0x21e` of the entry;
    /// `[G]` drive current, pre-emphasis, post-cursor 2).
    pub drive_current: u8,
    pub pre_emphasis: u8,
    pub post_cursor2: u8,
    /// `0x61c1b8` bits 30:28 (`obj+0x21f`, 3 bits).
    pub tx_current: u8,
    /// `0x61c1b8` bits 27:25 (`obj+0x755`, 3 bits).
    pub tx_mode: u8,
    /// `0x61c1b8` bits 23:22 (`obj+0x224`, 2 bits).
    pub tx_field_23_22: u8,
    /// `0x61c038` (`obj+0x240` of the entry).
    pub lane_cfg: u32,
    /// The alternative `0x61c014` commit (`_nv025941rm` `param_8`).
    pub alt_commit: bool,
}

/// Phase 4, in stock's order: the entry's drive nibbles in `0x61c00c`, the `0x61c1b8` lane
/// fields, the `0x61c038` lane configuration, the SOR DP PLL enable commit on `0x61c014`, 5 ms
/// for lock, the PLL reset bit cleared, then the `_nv057078rm` TX ready gate: when `0x61c1b8`
/// bit 13 is already set, a short delay and [`TxReady::AlreadyOn`] without waiting (stock
/// logs it); otherwise wait for `0x61c144` bit 0 of `sublink`.
pub fn tx_enable<R, D>(
    regs: &mut R,
    sor: u32,
    sublink: u32,
    tx: &TxEnable,
    poll: Poll,
    mut delay: D,
) -> Result<TxReady, NvStatus>
where
    R: RegisterIo + ?Sized,
    D: FnMut(u32),
{
    check_indices(sor, sublink)?;
    let s = soff(sor);
    let pll0 = REG_PDISP_SOR0_PLL0 + s;
    let cur = regs.read32(pll0)?;
    regs.write32(
        pll0,
        padctl_value(
            cur,
            tx.drive_current as u32,
            tx.pre_emphasis as u32,
            tx.post_cursor2 as u32,
        ),
    )?;
    let tx_ctl = SOR_TX_CTL + s;
    let cur = regs.read32(tx_ctl)?;
    regs.write32(
        tx_ctl,
        (cur & TX_CTL_KEEP)
            | ((tx.tx_current as u32 & 7) << 28)
            | ((tx.tx_mode as u32 & 7) << 25)
            | ((tx.tx_field_23_22 as u32 & 3) << 22),
    )?;
    regs.write32(SOR_LANE_CFG + s, tx.lane_cfg)?;
    let pll2 = REG_PDISP_SOR0_PLL2 + s;
    let (keep, on) = if tx.alt_commit {
        (PLL2_TX_KEEP_ALT, PLL2_TX_ON_ALT)
    } else {
        (PLL2_TX_KEEP, PLL2_TX_ON)
    };
    rmw(regs, pll2, !keep, on)?;
    delay(PLL2_STEP_US);
    rmw(regs, pll2, PLL2_TX_SETTLE, 0)?;
    if regs.read32(tx_ctl)? & TX_CTL_ALREADY_ON != 0 {
        delay(TX_ALREADY_ON_DELAY_US);
        return Ok(TxReady::AlreadyOn);
    }
    delay(TX_READY_DELAY_US);
    let status = SOR_TX_STATUS + sublink_off(sor, sublink);
    poll_until_checked(
        poll.iters,
        poll.step_us,
        || regs.read32(status),
        |v| !is_pri_fault_word(v) && v & TX_STATUS_READY != 0,
        delay,
    )
    .map(|_| TxReady::Ready)
}

/// `[G]` TX ready poll budget: 10 ms in 10 us steps. Stock waits `obj+0x1e18 * 100` in its
/// timer's units; the multiplier is not read.
pub const G_TX_READY_POLL: Poll = Poll {
    iters: 1000,
    step_us: 10,
};

/// `[G]` SOR power-up poll budget: 100 ms in 5 us steps, as the TMDS takeover path uses
/// (stock's budget is `0x5bb` timer units).
pub const G_POWER_POLL: Poll = Poll {
    iters: 20_000,
    step_us: 5,
};

// Phase 5: lane mask and LINKCTL (`_nv057140rm`, `_nv056780rm`) `[S]`.

/// DP LINKCTL of (SOR, sublink), `+ sublink_off`: bit 0 enable, bit 1 cleared on enable, the
/// lane enable mask `(1 << lanes) - 1` in bits 23:16 (`_nv057140rm`: lane count 1, 2, 4, 8 ->
/// `0x01`, `0x03`, `0x0f`, `0xff`) `[S]`, `[R]` `0x0f` / `0x03` / `0x01` in 4-, 2- and 1-lane
/// modes.
pub const LINKCTL: u32 = 0x0061_c10c;
pub const LINKCTL_ENABLE: u32 = 1 << 0;
const LINKCTL_BIT1: u32 = 1 << 1;
const LINKCTL_LANES_SHIFT: u32 = 16;
const LINKCTL_LANES_MASK: u32 = 0x00ff_0000;

/// The lane enable mask of the running link from a LINKCTL readback (bits 23:16), to compare
/// with [`lanes_mask`].
pub const fn running_lane_mask(linkctl: u32) -> u8 {
    ((linkctl & LINKCTL_LANES_MASK) >> LINKCTL_LANES_SHIFT) as u8
}
/// Second copy of the lane mask in bits 3:0 `[R]`; writers `_nv057172rm` and kin `[S]`. Bits
/// 11:8 hold a drive value (`gp10x_sor_dp_link`, `_nv057174rm`). The
/// register is per sublink like the other `0x61c1xx` lane registers (`+ sublink_off`; `[G]`
/// for the sublink stride: the `[R]` values are all sublink 0).
pub const LANE_MASK_MIRROR: u32 = 0x0061_c130;
const LANE_MASK_MIRROR_MASK: u32 = 0xf;

/// LINKCTL address of (`sor`, `sublink`) `[S]`.
pub const fn linkctl_reg(sor: u32, sublink: u32) -> u32 {
    LINKCTL + sublink_off(sor, sublink)
}

/// The lane mask of `lanes` into LINKCTL bits 23:16, nothing else (`_nv057140rm`, the SOR
/// HAL's lane-count op, which stock's training calls before clock recovery). Returns the
/// mask. `NOT_SUPPORTED` for a lane count other than 1, 2, 4, before any write.
pub fn set_lane_count<R: RegisterIo + ?Sized>(
    regs: &mut R,
    sor: u32,
    sublink: u32,
    lanes: u8,
) -> Result<u8, NvStatus> {
    check_indices(sor, sublink)?;
    let mask = lanes_mask(lanes).ok_or(NOT_SUPPORTED)?;
    rmw(
        regs,
        linkctl_reg(sor, sublink),
        LINKCTL_LANES_MASK,
        u32::from(mask) << LINKCTL_LANES_SHIFT,
    )?;
    Ok(mask)
}

/// Phase 5: the lane mask into LINKCTL bits 23:16 and `0x61c130` bits 3:0, then the link
/// enable. `NOT_SUPPORTED` for a lane count other than 1, 2, 4, before any write.
pub fn lane_mask_and_linkctl<R: RegisterIo + ?Sized>(
    regs: &mut R,
    sor: u32,
    sublink: u32,
    lanes: u8,
) -> Result<(), NvStatus> {
    let mask = u32::from(set_lane_count(regs, sor, sublink, lanes)?);
    let linkctl = linkctl_reg(sor, sublink);
    rmw(
        regs,
        LANE_MASK_MIRROR + sublink_off(sor, sublink),
        LANE_MASK_MIRROR_MASK,
        mask,
    )?;
    rmw(regs, linkctl, LINKCTL_BIT1, LINKCTL_ENABLE)
}

#[cfg(test)]
#[path = "gp10x_sor_bringup_tests.rs"]
mod tests;
