//! Pascal (GP10x) SOR DisplayPort link operations for the `dp_link_train` state machine:
//! [`Gp10xDpLink`] implements [`DpSorLink`] on the SOR registers and [`DpcdAux`] on the GP10x
//! AUX HAL (`gp10x_aux`). The bring-up of a dark SOR (power, pad, TX, link enable) is
//! `gp10x_sor_bringup`.
//!
//! Evidence tags (static analysis of the stock 580.178.04 module): `[S]` read from the binary,
//! `[R]` read back from a GP106, `[G]` inferred. Every `[G]` value is a `G_`-prefixed constant
//! or is called out where it is used; none is presented as fact.
//!
//! `[S]` Stock trains a GP10x link with the CR / EQ loop `_nv000913rm` (reached from the DP
//! control call through `_nv026557rm`). Its SOR side is a handful of plain register writes
//! through the SOR HAL, each in effect once written, with no commit, update or sequencer step
//! (`soff = sor * 0x800`, `sublink_off = (sor * 0x10 + sublink) * 0x80`):
//!
//! - lane count: LINKCTL `0x61c10c + sublink_off` bits 23:16 (`_nv057140rm`);
//! - link rate: `0x612300 + soff` bits 22:18, the DPCD bandwidth code, only when it changes
//!   (`_nv057155rm`);
//! - training pattern: the byte of each active lane in `0x61c110 + soff + sublink * 0x1c`,
//!   bits 4:0, bits 7:5 kept (`_nv057185rm`, [`pattern_bits`]);
//! - drive: the byte of each active lane in `0x61c118` and `0x61c120` (`+ sublink_off`) from
//!   the VBIOS drive table, for lane 3 also byte 0 of `0x61c11c` and `0x61c124`
//!   (`_nv057145rm`, `_nv057143rm`), then `0x61c130` bits 11:8 (`_nv057174rm`).
//!
//! `[R]` On a GP106 whose GOP trained HBR2 x4 at swing 2 / pre-emphasis 1, every lane's byte of
//! `0x61c118` and byte 0 of `0x61c11c` hold that entry's drive current from the board's DP
//! table, every lane's byte of `0x61c120` and byte 0 of `0x61c124` its pre-emphasis value,
//! `0x61c130` bits 11:8 its TX power-up value, and the pattern register idles at `0x50505050`.
//!
//! Not part of training, and never written here: [`DP_UPDATE`] (`0x61c150`, a SOR link-state
//! request the attach and detach paths `_nv056904rm` / `_nv056829rm` issue; `[R]` set by hand
//! on a running link it never completes and the sink drops the link) and [`SEQ`] (`0x61c280`,
//! used by the head attach sequence `_nv057044rm`). `0x61c0ec` / `0x61c0e8` are never written
//! either: RM never writes them, the SOR derives them;
//! [`expected_lane_mask`] is for a read-back check only.
//!
//! `0x61c00c` keeps the 5 / 5 / 3 default of bring-up phase 3; the trained levels go to the
//! per-lane registers above.
//!
//! No MSA or TU: on GP10x SST stock leaves `0x61c154..0x61c164` at 0 and the SOR derives them
//! from the head raster (`[R]`), see [`Gp10xDpLink::stream_attributes`].

use crate::gpu::bar0_poll::poll_until_checked;
use crate::gpu::dp_link_train::{
    lanes_mask, DpSorLink, DpcdAux, LaneDrive, LinkConfig, LinkRate, SourceCaps, TrainingPattern,
};
use crate::gpu::gp10x_aux::{self, wire, AuxError, AUX_MAX_BYTES, REPLY_ACK};
use crate::gpu::gp10x_dp_drive::DpDriveLuts;
use crate::gpu::gp10x_dp_script::ScriptIo;
use crate::gpu::gp10x_sor_bringup::{
    check_indices, linkctl_reg, padctl_default, set_lane_count, set_link_bw, soff, sublink_off,
    Poll, LANE_MASK_MIRROR, LINKCTL_ENABLE,
};
use crate::gpu::registers::{rmw32 as rmw, RegisterIo};
use crate::le::idx;
use crate::rmapi::status::{INVALID_ARGUMENT, INVALID_DATA, INVALID_STATE, NOT_SUPPORTED};
use nv_rs_abi::NvStatus;

/// Per-lane TX pattern register, `+ soff + sublink * 0x1c`, lane `n` in byte `n` `[S]`
/// (`_nv057185rm`).
pub const PATTERN: u32 = 0x0061_c110;
pub const PATTERN_SUBLINK_STRIDE: u32 = 0x1c;
/// The bits of a lane's byte stock rewrites; bits 7:5 are kept `[S]`.
const PATTERN_BYTE_CLEAR: u32 = 0x1f;
/// Bit 4 of a lane's pattern byte, set exactly with the patterns sent scrambled (normal video
/// and TPS4) `[S]`; that it is the scrambler enable is `[G]`.
pub const PATTERN_SCRAMBLED: u32 = 1 << 4;

/// Per-lane drive bytes, `+ sublink_off`: lanes 0..3 in bytes 0..3 `[S]`.
pub const LANE_DRIVE: u32 = 0x0061_c118;
/// Byte 0 takes lane 3's [`LANE_DRIVE`] value again `[S]` (`_nv057145rm`).
pub const LANE_DRIVE_HI: u32 = 0x0061_c11c;
/// Per-lane pre-emphasis bytes and their lane-3 copy, `+ sublink_off` `[S]`. The names
/// "drive" and "pre-emphasis" are `[G]`; which table value goes to which register is `[S]`.
pub const LANE_PREEMPH: u32 = 0x0061_c120;
pub const LANE_PREEMPH_HI: u32 = 0x0061_c124;
/// The drive table's TX power-up value in bits 11:8 of `0x61c130 + sublink_off`
/// ([`LANE_MASK_MIRROR`]) `[S]` (`_nv057174rm`, the GP10x body; `[R]` the table's value
/// for the GOP's trained levels). One field for all lanes: stock writes it once per lane, so
/// the last lane's value stays.
const TX_PU_SHIFT: u32 = 8;
/// Lane power, bits 3:0 of the same register `[S]`.
const LANE_POWER_MASK: u32 = 0xf;
const TX_PU_MASK: u32 = 0xf << TX_PU_SHIFT;

/// Pad calibration op, `+ soff` `[S]` (`_nv057062rm`): bit 31 go / busy (self-clearing), bits
/// 23:16 the op code `0x11`, bit 28 error. Bits 8:0 hold a lane-count dependent parameter
/// the drive-table code writes (`[R]` `0x108` / `0x11c` / `0x11e` for 4 / 2 / 1 lanes); left
/// as found. What the op calibrates is `[G]`. Stock's training loop does not run it.
pub const PAD_CAL: u32 = 0x0061_c034;
const PAD_CAL_GO: u32 = 0x8011_0000;
const PAD_CAL_BUSY: u32 = 1 << 31;
const PAD_CAL_ERROR: u32 = 1 << 28;

/// SOR sequencer control, `+ soff` `[S]`: used by the head attach sequence (`_nv057044rm`),
/// not by training. Named for read-back only.
pub const SEQ: u32 = 0x0061_c280;
/// SOR link-state request, `+ soff` `[S]` (`_nv056836rm`): bit 31 go, bit 29 done, bit 30
/// enable; issued by the attach and detach paths, not by training. Named for read-back only.
pub const DP_UPDATE: u32 = 0x0061_c150;
/// Link trainability, `+ soff` `[S]`: stock aborts training when bit 0 is set.
pub const DP_TRAIN_BLOCK: u32 = 0x0061_c1e0;
const DP_TRAIN_BLOCKED: u32 = 1 << 0;

/// Lane enable mask, `+ soff`: written by the SOR, not by RM. Read back only.
pub const LANE_ENABLE: u32 = 0x0061_c0ec;
/// `[R]` 4 lanes (four data lanes and one more sub-channel).
pub const LANE_MASK_4: u32 = 0x1f;
/// `[G]` 2 lanes: a contiguous low mask by the 4-lane pattern; not read back yet.
pub const G_LANE_MASK_2: u32 = 0x7;
/// `[G]` 1 lane; not read back yet.
pub const G_LANE_MASK_1: u32 = 0x3;

/// What a GP10x SOR drives: up to HBR2 on four lanes (`[G]` for HBR3: the rate code exists,
/// that the GP106 PLL locks it does not), TPS3, all DP voltage swing and
/// pre-emphasis levels (the VBIOS table has all ten pairs). TPS4: the pattern op takes it
/// (`_nv057185rm`), but stock also gates it on a per-GPU flag not resolved for GP10x, so it
/// stays off (`[G]`).
pub const GP10X_SOURCE: SourceCaps = SourceCaps {
    max_rate: LinkRate::Hbr2,
    max_lanes: 4,
    tps3: true,
    tps4: false,
    enhanced_framing: true,
    downspread: false,
    max_swing: 3,
    max_pre_emphasis: 3,
};

/// `[S]` The pattern code of `p` in `_nv057185rm`: 0 normal, 1..3 TPS1..TPS3, `0xb` TPS4.
pub const fn pattern_code(p: TrainingPattern) -> u32 {
    match p {
        TrainingPattern::Disabled => 0,
        TrainingPattern::Tps1 => 1,
        TrainingPattern::Tps2 => 2,
        TrainingPattern::Tps3 => 3,
        TrainingPattern::Tps4 => 0xb,
    }
}

/// `[S]` Bits 4:0 of a lane's pattern byte for `p`: the code, plus [`PATTERN_SCRAMBLED`] for
/// normal video and TPS4. With the idle byte's bit 6: `0x50` normal, `0x41` / `0x42` / `0x43`
/// TPS1..TPS3, `0x5b` TPS4.
pub const fn pattern_bits(p: TrainingPattern) -> u32 {
    match p {
        TrainingPattern::Disabled | TrainingPattern::Tps4 => pattern_code(p) | PATTERN_SCRAMBLED,
        _ => pattern_code(p),
    }
}

/// `cur` with byte `n` of every lane `n` in `lane_mask` set to `value` in the bits stock
/// rewrites.
pub const fn per_lane_bytes(cur: u32, clear: u32, value: u32, lane_mask: u8) -> u32 {
    let mut v = cur;
    let mut lane = 0u32;
    while lane < 4 {
        if lane_mask & (1 << lane) != 0 {
            v = (v & !(clear << (lane * 8))) | ((value & clear) << (lane * 8));
        }
        lane += 1;
    }
    v
}

/// The `0x61c0ec` value the SOR should produce for `lanes` (read-back check).
pub const fn expected_lane_mask(lanes: u8) -> Option<u32> {
    match lanes {
        4 => Some(LANE_MASK_4),
        2 => Some(G_LANE_MASK_2),
        1 => Some(G_LANE_MASK_1),
        _ => None,
    }
}

/// `[G]` pad calibration poll: 1 ms in 1 us steps. Stock arms its default timeout (not
/// read).
pub const G_PAD_CAL_POLL: Poll = Poll {
    iters: 1000,
    step_us: 1,
};

const fn aux_status(e: AuxError) -> NvStatus {
    NvStatus(e.nv_status())
}

/// DPCD access of the sink on one AUX port, with no link behind it. The pad must be powered
/// (`gp10x_aux::AuxPad`).
pub struct PortDpcd<'a, R: RegisterIo, D: FnMut(u32)> {
    pub regs: &'a mut R,
    pub port: u32,
    pub delay: &'a mut D,
}

impl<R: RegisterIo, D: FnMut(u32)> PortDpcd<'_, R, D> {
    fn dpcd_status(done: Result<gp10x_aux::AuxDone, AuxError>, len: usize) -> Result<(), NvStatus> {
        let d = done.map_err(aux_status)?;
        if d.reply != REPLY_ACK || d.count != len {
            return Err(INVALID_DATA);
        }
        Ok(())
    }
}

impl<R: RegisterIo, D: FnMut(u32)> DpcdAux for PortDpcd<'_, R, D> {
    /// Native reads of at most 16 bytes each; a NACK or a short reply fails.
    fn dpcd_read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NvStatus> {
        let mut off = 0usize;
        while off < buf.len() {
            let n = (buf.len() - off).min(AUX_MAX_BYTES);
            let mut chunk = [0u8; AUX_MAX_BYTES];
            let done = gp10x_aux::aux_read(
                self.regs,
                self.port,
                wire::NATIVE_READ,
                addr + off as u32,
                n,
                &mut chunk,
                &mut *self.delay,
            );
            Self::dpcd_status(done, n)?;
            idx::copy(&mut buf[off..off + n], &chunk[..n]);
            off += n;
        }
        Ok(())
    }

    /// Native writes of at most 16 bytes each; a NACK fails.
    fn dpcd_write(&mut self, addr: u32, data: &[u8]) -> Result<(), NvStatus> {
        let mut off = 0usize;
        while off < data.len() {
            let n = (data.len() - off).min(AUX_MAX_BYTES);
            let done = gp10x_aux::aux_write(
                self.regs,
                self.port,
                wire::NATIVE_WRITE,
                addr + off as u32,
                &data[off..off + n],
                false,
                &mut *self.delay,
            );
            let d = done.map_err(aux_status)?;
            if d.reply != REPLY_ACK {
                return Err(INVALID_DATA);
            }
            off += n;
        }
        Ok(())
    }
}

/// One DP link of a GP10x SOR, with its AUX port and the board's drive table.
pub struct Gp10xDpLink<'a, R: RegisterIo, D: FnMut(u32)> {
    regs: &'a mut R,
    sor: u32,
    sublink: u32,
    aux_port: u32,
    luts: &'a DpDriveLuts,
    delay: D,
    /// Lane mask of the configured link (bit `n` = lane `n`).
    lane_mask: u8,
    /// Pad calibration poll.
    pub pad_cal_poll: Poll,
    /// Run the pad calibration op after a drive change. Off by default: stock's training loop
    /// has no such op; the op itself is `_nv057062rm`.
    pub pad_cal_on_drive: bool,
}

impl<'a, R: RegisterIo, D: FnMut(u32)> Gp10xDpLink<'a, R, D> {
    /// A link on `sor` / `sublink`, AUX on `aux_port`, drive levels from `luts`. The SOR must
    /// be up (`gp10x_sor_bringup` phases 1 to 5, or a link the GOP lit) and the AUX pad
    /// powered (`gp10x_aux::AuxPad`) for the duration.
    pub fn new(
        regs: &'a mut R,
        sor: u32,
        sublink: u32,
        aux_port: u32,
        luts: &'a DpDriveLuts,
        delay: D,
    ) -> Result<Self, NvStatus> {
        check_indices(sor, sublink)?;
        if aux_port >= gp10x_aux::AUX_PORTS {
            return Err(INVALID_ARGUMENT);
        }
        Ok(Self {
            regs,
            sor,
            sublink,
            aux_port,
            luts,
            delay,
            lane_mask: 0,
            pad_cal_poll: G_PAD_CAL_POLL,
            pad_cal_on_drive: false,
        })
    }

    /// `false` when [`DP_TRAIN_BLOCK`] bit 0 is set: stock does not train such a link.
    pub fn link_trainable(&mut self) -> Result<bool, NvStatus> {
        Ok(self.regs.read32(DP_TRAIN_BLOCK + soff(self.sor))? & DP_TRAIN_BLOCKED == 0)
    }

    /// The link's LINKCTL register.
    pub const fn linkctl(&self) -> u32 {
        linkctl_reg(self.sor, self.sublink)
    }

    /// Reads `0x61c0ec` and compares it with [`expected_lane_mask`].
    pub fn lane_mask_matches(&mut self, lanes: u8) -> Result<bool, NvStatus> {
        let want = expected_lane_mask(lanes).ok_or(INVALID_ARGUMENT)?;
        Ok(self.regs.read32(LANE_ENABLE + soff(self.sor))? == want)
    }

    /// MSA and TU on GP10x SST: nothing to program. Stock leaves the MSA words
    /// `0x61c154..0x61c15c` and the DP config pair `0x61c160` / `0x61c164` at 0 and the SOR
    /// derives both from the head raster; a native 4K mode came up through the Core channel
    /// update alone (`[R]`). Kept as an explicit step so a caller sees it is
    /// deliberate.
    pub const fn stream_attributes(&self) -> Result<(), NvStatus> {
        Ok(())
    }

    /// Runs the pad calibration op: refuses when the error bit is already set, starts it and
    /// waits for go to clear; an error bit after the op fails too.
    fn pad_calibrate(&mut self) -> Result<(), NvStatus> {
        let reg = PAD_CAL + soff(self.sor);
        let cur = self.regs.read32(reg)?;
        if cur & PAD_CAL_ERROR != 0 {
            return Err(INVALID_STATE);
        }
        self.regs.write32(reg, cur | PAD_CAL_GO)?;
        let regs = &mut *self.regs;
        let v = poll_until_checked(
            self.pad_cal_poll.iters,
            self.pad_cal_poll.step_us,
            || regs.read32(reg),
            |v| v & PAD_CAL_BUSY == 0,
            &mut self.delay,
        )?;
        if v & PAD_CAL_ERROR != 0 {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    /// `[S]` `_nv056908rm`, which stock's `_nv026557rm` runs between the lane count and clock
    /// recovery: the power bits (`0x61c130` bits 3:0) of the lanes above `lanes` off, then the
    /// pad calibration op. `[R]` on a GTX 1070, `0x3` / `0x1` on a two- / one-lane link.
    ///
    /// `[G]` Stock keeps lanes 1 and 2 instead of 0 and 1 when a per-SOR flag (`_nv056901rm`)
    /// says so; its source is not resolved, and it is clear on that GTX 1070.
    pub fn power_down_unused_lanes(&mut self, lanes: u8) -> Result<(), NvStatus> {
        let used = u32::from(lanes_mask(lanes).ok_or(NOT_SUPPORTED)?);
        rmw(
            self.regs,
            LANE_MASK_MIRROR + sublink_off(self.sor, self.sublink),
            LANE_POWER_MASK & !used,
            0,
        )?;
        self.pad_calibrate()
    }

    fn port_dpcd(&mut self) -> PortDpcd<'_, R, D> {
        PortDpcd {
            regs: &mut *self.regs,
            port: self.aux_port,
            delay: &mut self.delay,
        }
    }
}

impl<R: RegisterIo, D: FnMut(u32)> RegisterIo for Gp10xDpLink<'_, R, D> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.regs.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.regs.write32(offset, value)
    }
}

/// VBIOS scripts run on the link's registers and its AUX port.
impl<R: RegisterIo, D: FnMut(u32)> ScriptIo for Gp10xDpLink<'_, R, D> {
    fn script_delay_us(&mut self, us: u32) {
        (self.delay)(us)
    }
}

impl<R: RegisterIo, D: FnMut(u32)> DpcdAux for Gp10xDpLink<'_, R, D> {
    fn dpcd_read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NvStatus> {
        self.port_dpcd().dpcd_read(addr, buf)
    }
    fn dpcd_write(&mut self, addr: u32, data: &[u8]) -> Result<(), NvStatus> {
        self.port_dpcd().dpcd_write(addr, data)
    }
}

impl<R: RegisterIo, D: FnMut(u32)> DpSorLink for Gp10xDpLink<'_, R, D> {
    /// The lane mask into LINKCTL bits 23:16, then the link rate when it changes, as stock's
    /// training does before clock recovery (`_nv057140rm`, `_nv057155rm`). The link enable,
    /// power and PLL stay as they are (bring-up phase 5 enables the link). `NOT_SUPPORTED`
    /// before any write for a lane count other than 1, 2, 4.
    fn set_link_config(&mut self, cfg: &LinkConfig) -> Result<(), NvStatus> {
        // A request refused before any write leaves the configured lanes as they are.
        check_indices(self.sor, self.sublink)?;
        lanes_mask(cfg.lanes).ok_or(NOT_SUPPORTED)?;
        // From here a partial write leaves the lane mask unknown.
        self.lane_mask = 0;
        let mask = set_lane_count(self.regs, self.sor, self.sublink, cfg.lanes)?;
        set_link_bw(self.regs, self.sor, cfg.rate)?;
        self.lane_mask = mask;
        Ok(())
    }

    /// The pattern bits of every configured lane's byte in one read-modify-write
    /// (`_nv057185rm`); in effect once written.
    fn set_training_pattern(&mut self, pattern: TrainingPattern) -> Result<(), NvStatus> {
        if self.lane_mask == 0 {
            return Err(INVALID_STATE);
        }
        let reg = PATTERN + soff(self.sor) + self.sublink * PATTERN_SUBLINK_STRIDE;
        let cur = self.regs.read32(reg)?;
        self.regs.write32(
            reg,
            per_lane_bytes(
                cur,
                PATTERN_BYTE_CLEAR,
                pattern_bits(pattern),
                self.lane_mask,
            ),
        )
    }

    /// Each active lane's VBIOS drive-table entry at (its swing, its pre-emphasis,
    /// post-cursor 0), as stock's `_nv057145rm` / `_nv057143rm` / `_nv057174rm`: the drive value
    /// into the lane's byte of `0x61c118`, the pre-emphasis value into its byte of `0x61c120`,
    /// lane 3's values also into byte 0 of `0x61c11c` / `0x61c124`, then the last lane's TX
    /// power-up value into `0x61c130` bits 11:8. Optionally the pad calibration op after it.
    ///
    /// The table field each register takes is `[S]` (stock's LUT words `+0x1118` / `+0x1018`
    /// / `+0x1218`) matched to the parser's fields by the `[R]` readback in the module docs.
    /// All lookups happen before the first write; a missing table entry is `NOT_SUPPORTED`.
    fn set_drive(&mut self, lanes: u8, drive: &[LaneDrive; 4]) -> Result<(), NvStatus> {
        if lanes == 0 || lanes > 4 {
            return Err(INVALID_ARGUMENT);
        }
        let mut dc = [0u32; 4];
        let mut pe = [0u32; 4];
        let mut pu = 0u32;
        let mut l = 0usize;
        while l < lanes as usize {
            let vs = drive[l].swing.min(3);
            let p = drive[l].pre_emphasis.min(3 - vs);
            let v = self.luts.lookup(vs, p, 0).ok_or(NOT_SUPPORTED)?;
            dc[l] = v.drive_current & 0xff;
            pe[l] = v.preemphasis & 0xff;
            pu = v.tx_pu;
            l += 1;
        }
        let base = sublink_off(self.sor, self.sublink);
        for (reg, hi, vals) in [
            (LANE_DRIVE, LANE_DRIVE_HI, &dc),
            (LANE_PREEMPH, LANE_PREEMPH_HI, &pe),
        ] {
            let mut cur = self.regs.read32(reg + base)?;
            let mut l = 0usize;
            while l < lanes as usize {
                cur = per_lane_bytes(cur, 0xff, vals[l], 1 << l);
                l += 1;
            }
            self.regs.write32(reg + base, cur)?;
            if lanes == 4 {
                rmw(self.regs, hi + base, 0xff, vals[3])?;
            }
        }
        rmw(
            self.regs,
            LANE_MASK_MIRROR + base,
            TX_PU_MASK,
            (pu << TX_PU_SHIFT) & TX_PU_MASK,
        )?;
        if self.pad_cal_on_drive {
            self.pad_calibrate()
        } else {
            Ok(())
        }
    }

    /// Link disabled, `0x61c00c` back to the 5 / 5 / 3 default. The
    /// lane mask, link clock and SOR power stay as they are.
    fn link_off(&mut self) -> Result<(), NvStatus> {
        rmw(self.regs, self.linkctl(), LINKCTL_ENABLE, 0)?;
        padctl_default(self.regs, self.sor)
    }

    fn delay_us(&mut self, us: u32) {
        (self.delay)(us)
    }
}

#[cfg(test)]
#[path = "gp10x_sor_dp_link_tests.rs"]
mod tests;
