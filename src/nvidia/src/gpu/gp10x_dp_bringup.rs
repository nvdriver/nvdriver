//! Lighting a dark DisplayPort link on a Pascal (GP10x) SOR, and turning it off again.
//!
//! `[S]` (580.178.04) The order is that of `_nv026557rm`, the body of the DP link control: pad
//! link power (`gp10x_pad_link`), spread on / off script, crossbar route (`_nv022900rm`), "before training" script, then per
//! link configuration the link-rate script, rate and lane count, unused lanes off
//! (`_nv056908rm`), enhanced framing (`_nv026559rm`), clock recovery and channel equalisation
//! (`dp_link_train`), and the "after training" script. A request for no lanes runs
//! the "link disable" script instead, and only on a link that is on, then powers the pad link
//! down. All of it happens before
//! the Core channel update attaches the head; what belongs to the head is [`HeadTransport`]
//! before that update, and the clock script (`gp10x_dp_script`) in supervisor 2.
//!
//! `[R]` On a GTX 1070 (GP104) with a two-lane HBR sink these scripts account for every SOR
//! register that differs between a dark card and stock's lit link.

use crate::gpu::dp_dsc::calc_sst_watermark_no_fec;
use crate::gpu::dp_link_train::{
    initial_config, read_sink_caps, train_link, wake_sink, DpSorLink, DpcdAux, LaneDrive,
    LinkConfig, LinkRate, TrainError, Trained, TrainingPattern,
};
use crate::gpu::evo_v0205::gp10x_tmds_link_route;
use crate::gpu::gp10x_dp_drive::DpOutput;
use crate::gpu::gp10x_dp_script::{check, run, ScriptError, ScriptTables, Target};
use crate::gpu::gp10x_pad_link::{pad_link, power_down, power_up};
use crate::gpu::gp10x_sor_bringup::{Poll, LINKCTL_ENABLE};
use crate::gpu::gp10x_sor_dp_link::{Gp10xDpLink, GP10X_SOURCE};
use crate::gpu::registers::{rmw32, RegisterIo};
use crate::le;
use crate::rmapi::status::{INVALID_DATA, NOT_SUPPORTED, TIMEOUT};
use nv_rs_abi::NvStatus;

/// `[S]` Script pointers in a DP info table output record (`_nv049179rm`).
const RECORD_BEFORE: usize = 0x5;
const RECORD_AFTER: usize = 0x7;
const RECORD_RATES: usize = 0x9;
const RECORD_SPREAD_OFF: usize = 0xd;
const RECORD_DISABLE: usize = 0xf;
/// The link-rate table: one `{DPCD rate code u8, script u16}` per DP 1.4 rate.
const RATE_ENTRIES: usize = 4;
const RATE_ENTRY_LEN: usize = 3;

/// `[S]` LINKCTL bit 14 (`_nv026559rm`).
const LINKCTL_ENHANCED_FRAMING: u32 = 1 << 14;
/// `[G]` The pad calibration of a link that was just powered: up to 100 ms (stock arms its
/// default timeout, which was not read).
const PAD_CAL_POLL: Poll = Poll {
    iters: 20_000,
    step_us: 5,
};

/// Bits per pixel of every mode this driver sets on Pascal.
pub const BPP: u32 = 24;

/// The scripts of one DP output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpScripts {
    pub tables: ScriptTables,
    before: usize,
    after: usize,
    spread_off: usize,
    disable: usize,
    rates: [(u8, usize); RATE_ENTRIES],
}

/// Why a link did not come up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LightError {
    /// The board's scripts cannot be read or hold something unknown; nothing was written.
    Script(ScriptError),
    Train(TrainError),
}

impl From<ScriptError> for LightError {
    fn from(e: ScriptError) -> Self {
        Self::Script(e)
    }
}

impl From<TrainError> for LightError {
    fn from(e: TrainError) -> Self {
        Self::Train(e)
    }
}

impl From<NvStatus> for LightError {
    fn from(s: NvStatus) -> Self {
        Self::Train(TrainError::Hw(s))
    }
}

/// A script failure inside a training step, whose error type is a status.
const fn script_status(e: ScriptError) -> NvStatus {
    match e {
        ScriptError::Hw(s) => s,
        ScriptError::Timeout(_) => TIMEOUT,
        _ => INVALID_DATA,
    }
}

impl DpScripts {
    /// The scripts of DP info table record `record`.
    pub fn load(rom: &[u8], tables: ScriptTables, record: &DpOutput) -> Result<Self, ScriptError> {
        let ptr = |at: usize| match le::get::u16(rom, at) {
            Some(p) if p != 0 => Ok(usize::from(p)),
            _ => Err(ScriptError::Bounds),
        };
        let mut s = Self {
            tables,
            before: ptr(record.offset + RECORD_BEFORE)?,
            after: ptr(record.offset + RECORD_AFTER)?,
            spread_off: ptr(record.offset + RECORD_SPREAD_OFF)?,
            disable: ptr(record.offset + RECORD_DISABLE)?,
            rates: [(0, 0); RATE_ENTRIES],
        };
        let list = ptr(record.offset + RECORD_RATES)?;
        let mut i = 0usize;
        while i < RATE_ENTRIES {
            let e = list + i * RATE_ENTRY_LEN;
            let code = rom.get(e).copied().ok_or(ScriptError::Bounds)?;
            s.rates[i] = (code, ptr(e + 1)?);
            i += 1;
        }
        Ok(s)
    }

    /// `[S]` `_nv000293rm`: the entry with exactly this rate code.
    fn rate_script(&self, rate: LinkRate) -> Option<usize> {
        let mut i = 0usize;
        while i < RATE_ENTRIES {
            if self.rates[i].0 == rate.bw_code() {
                return Some(self.rates[i].1);
            }
            i += 1;
        }
        None
    }

    /// Decodes every script for `target` without running one: `Err` when the board needs
    /// something this driver does not know.
    pub fn check_all(&self, rom: &[u8], target: &Target) -> Result<(), ScriptError> {
        for s in [self.spread_off, self.before, self.after, self.disable] {
            check(rom, &self.tables, s, target, true)?;
        }
        for (_, s) in self.rates {
            check(rom, &self.tables, s, target, true)?;
        }
        Ok(())
    }
}

/// A link whose rate changes run the board's link-rate script first.
struct ScriptedLink<'l, 'a, R: RegisterIo, D: FnMut(u32)> {
    link: &'l mut Gp10xDpLink<'a, R, D>,
    rom: &'l [u8],
    scripts: &'l DpScripts,
    target: &'l Target,
}

impl<R: RegisterIo, D: FnMut(u32)> DpcdAux for ScriptedLink<'_, '_, R, D> {
    fn dpcd_read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NvStatus> {
        self.link.dpcd_read(addr, buf)
    }
    fn dpcd_write(&mut self, addr: u32, data: &[u8]) -> Result<(), NvStatus> {
        self.link.dpcd_write(addr, data)
    }
}

impl<R: RegisterIo, D: FnMut(u32)> DpSorLink for ScriptedLink<'_, '_, R, D> {
    fn set_link_config(&mut self, cfg: &LinkConfig) -> Result<(), NvStatus> {
        let script = self.scripts.rate_script(cfg.rate).ok_or(NOT_SUPPORTED)?;
        run(
            self.link,
            self.rom,
            &self.scripts.tables,
            script,
            self.target,
        )
        .map_err(script_status)?;
        self.link.set_link_config(cfg)?;
        self.link.power_down_unused_lanes(cfg.lanes)?;
        let framing = if cfg.enhanced_framing {
            LINKCTL_ENHANCED_FRAMING
        } else {
            0
        };
        let linkctl = self.link.linkctl();
        rmw32(self.link, linkctl, LINKCTL_ENHANCED_FRAMING, framing)
    }
    fn set_training_pattern(&mut self, pattern: TrainingPattern) -> Result<(), NvStatus> {
        self.link.set_training_pattern(pattern)
    }
    fn set_drive(&mut self, lanes: u8, drive: &[LaneDrive; 4]) -> Result<(), NvStatus> {
        self.link.set_drive(lanes, drive)
    }
    /// [`light`] runs the board's disable script after any failure.
    fn link_off(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn delay_us(&mut self, us: u32) {
        DpSorLink::delay_us(self.link, us)
    }
}

/// Lights the dark link `link` (on `target`, wired to pad macro `pad_macro`) for a mode of
/// `pclk_khz`. The SOR must be powered and the AUX pad on. Everything that can be refused is
/// refused before the first write to the SOR; a later failure ends with the link and its pad link
/// off.
pub fn light<R: RegisterIo, D: FnMut(u32)>(
    link: &mut Gp10xDpLink<'_, R, D>,
    rom: &[u8],
    scripts: &DpScripts,
    target: &Target,
    pad_macro: u32,
    pclk_khz: u32,
) -> Result<Trained, LightError> {
    scripts.check_all(rom, target)?;
    wake_sink(link)?;
    let sink = read_sink_caps(link)?;
    if initial_config(&GP10X_SOURCE, &sink, pclk_khz, BPP).is_none() {
        return Err(TrainError::ModeTooLarge.into());
    }
    if !link.link_trainable()? {
        return Err(NOT_SUPPORTED.into());
    }
    link.pad_cal_poll = PAD_CAL_POLL;
    let trained = sequence(link, rom, scripts, target, pad_macro, pclk_khz);
    if trained.is_err() {
        let _ = turn_off(link, rom, scripts, target, pad_macro);
    }
    trained
}

fn sequence<R: RegisterIo, D: FnMut(u32)>(
    link: &mut Gp10xDpLink<'_, R, D>,
    rom: &[u8],
    scripts: &DpScripts,
    target: &Target,
    pad_macro: u32,
    pclk_khz: u32,
) -> Result<Trained, LightError> {
    power_up(link, pad_link(pad_macro, target.link_b))?;
    run(link, rom, &scripts.tables, scripts.spread_off, target)?;
    route(link, target, pad_macro)?;
    run(link, rom, &scripts.tables, scripts.before, target)?;
    let mut hw = ScriptedLink {
        link: &mut *link,
        rom,
        scripts,
        target,
    };
    let trained = train_link(&mut hw, &GP10X_SOURCE, pclk_khz, BPP)?;
    run(link, rom, &scripts.tables, scripts.after, target)?;
    Ok(trained)
}

/// `[S]` `_nv022900rm`: SOR + 1 in bits 3:0 of the pad link's routing register and bit 4 for
/// link B. Bit 5 of the TMDS route is left to the before script, as stock does.
fn route<R: RegisterIo>(regs: &mut R, target: &Target, pad_macro: u32) -> Result<(), NvStatus> {
    const FIELD: u32 = 0x1f;
    let (reg, word) = gp10x_tmds_link_route(pad_macro, target.sor, target.link_b);
    rmw32(regs, reg, FIELD, word & FIELD)
}

fn turn_off<R: RegisterIo, D: FnMut(u32)>(
    link: &mut Gp10xDpLink<'_, R, D>,
    rom: &[u8],
    scripts: &DpScripts,
    target: &Target,
    pad_macro: u32,
) -> Result<(), LightError> {
    run(link, rom, &scripts.tables, scripts.disable, target)?;
    power_down(link, pad_link(pad_macro, target.link_b))?;
    Ok(())
}

/// Turns the link and its pad link off when the link is on, and the head's copy of its
/// link enable (`0x616600`, which the display script table's "off" script clears `[S]`).
/// `Ok(false)` when the link was off already.
pub fn extinguish<R: RegisterIo, D: FnMut(u32)>(
    link: &mut Gp10xDpLink<'_, R, D>,
    rom: &[u8],
    scripts: &DpScripts,
    target: &Target,
    pad_macro: u32,
) -> Result<bool, LightError> {
    check(rom, &scripts.tables, scripts.disable, target, true)?;
    let linkctl = link.linkctl();
    if link.read32(linkctl)? & LINKCTL_ENABLE == 0 {
        return Ok(false);
    }
    turn_off(link, rom, scripts, target, pad_macro)?;
    rmw32(
        link,
        HEAD_LINKCTL + target.head * HEAD_STRIDE,
        LINKCTL_ENABLE,
        0,
    )?;
    Ok(true)
}

const HEAD_STRIDE: u32 = 0x800;
/// The head's copy of LINKCTL.
pub const HEAD_LINKCTL: u32 = 0x0061_6600;
/// `[S]` Watermark in bits 5:0 (`_nv056561rm`, bit 27 always set).
pub const HEAD_WATERMARK: u32 = 0x0061_6610;
const WATERMARK_BASE: u32 = 0x0800_0000;
const WATERMARK_MASK: u32 = 0x3f;
/// `[S]` Symbols per lane in a horizontal blank, bits 16:0 (`_nv056576rm`).
pub const HEAD_HBLANK_SYMBOLS: u32 = 0x0061_6620;
const HBLANK_MASK: u32 = 0x1_ffff;
/// `[S]` Symbols per lane in a line of vertical blank, bits 20:0 (`_nv056581rm`).
pub const HEAD_VBLANK_SYMBOLS: u32 = 0x0061_6624;
const VBLANK_MASK: u32 = 0x1f_ffff;

/// The head's side of a DP single stream: how it packs one mode into one link configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadTransport {
    pub watermark: u32,
    pub hblank_symbols: u32,
    pub vblank_symbols: u32,
}

impl HeadTransport {
    /// `None` when the mode does not fit the link.
    pub fn new(cfg: &LinkConfig, pclk_khz: u32, hactive: u32, htotal: u32) -> Option<Self> {
        let w = calc_sst_watermark_no_fec(
            cfg.rate.rate_10m(),
            u32::from(cfg.lanes),
            cfg.enhanced_framing,
            u64::from(pclk_khz) * 1000,
            hactive,
            htotal,
            BPP,
            true,
        )
        .ok()?;
        Some(Self {
            watermark: w.watermark,
            hblank_symbols: w.hblank_sym,
            vblank_symbols: w.vblank_sym,
        })
    }

    pub fn program<R: RegisterIo>(&self, regs: &mut R, head: u32) -> Result<(), NvStatus> {
        if self.watermark > WATERMARK_MASK {
            return Err(NOT_SUPPORTED);
        }
        let h = head * HEAD_STRIDE;
        regs.write32(HEAD_WATERMARK + h, WATERMARK_BASE | self.watermark)?;
        rmw32(
            regs,
            HEAD_HBLANK_SYMBOLS + h,
            HBLANK_MASK,
            self.hblank_symbols & HBLANK_MASK,
        )?;
        rmw32(
            regs,
            HEAD_VBLANK_SYMBOLS + h,
            VBLANK_MASK,
            self.vblank_symbols & VBLANK_MASK,
        )
    }
}

#[cfg(test)]
#[path = "gp10x_dp_bringup_tests.rs"]
mod tests;
