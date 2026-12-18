//! GP10x (Pascal) DisplayPort AUX channel HAL: one AUX transaction on the PMGR AUX block.
//!
//! The stock 580.178.04 driver has two transaction functions, `_nv026154rm` (write) and
//! `_nv026138rm` (read), plus the acquire/release `_nv026228rm` and the per-pad power switch
//! `_nv026326rm` (`[D]`, static analysis of the stock module). This module follows them
//! register for register:
//!
//! 1. gate: AUXSTAT bit 28 (ready/HPD) must be set, else stock returns `0xffff`;
//! 2. read the global `0xdc60` / `0xdc68` masks (read only, `dc68 == 0` is not a block);
//! 3. acquire: clear `0xd968` bit 16, then poll AUXSTAT[23:20] == 0 for at most
//!    `max(0xd96c, 0x190)` us, else `0x65`;
//! 4. ADDR first, then the four DATA_WR dwords for a write;
//! 5. AUXCTL: setup strobe (bit 31 set, then clear), then start (bit 16), poll until the
//!    hardware clears bit 16 (40 ms), read AUXSTAT;
//! 6. AUXSTAT[19:16] 2 (AUX DEFER) or 8 (I2C DEFER): two retries 400 us apart, each with a
//!    fresh strobe, then `0x65`; AUXSTAT[11:8] != 0: write AUXSTAT back
//!    with the value read and fail; otherwise done: count = AUXSTAT[7:0] clamped to the
//!    requested length, re-strobe, copy DATA_RD for a read;
//! 7. release: set `0xd968` bit 16.
//!
//! The pad (`0xd97c + pad * 0x50` bit 0 = power down) is powered up around a burst of
//! transactions by [`AuxPad`] and restored afterwards, the way stock's modeset path powers
//! only the pad in use (`_nv026326rm(on=1)`, while `_nv026332rm` powers every pad down at
//! init).

use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::display::display_channels::{
    NV_ERR_GENERIC, NV_ERR_INVALID_ARGUMENT, NV_ERR_TIMEOUT,
};
use crate::gpu::registers::RegisterIo;
use crate::le::idx;

/// AUX register block of port 0; port `p` is at `AUX_BASE + p * AUX_STRIDE`.
pub const AUX_BASE: u32 = 0xd930;
pub const AUX_STRIDE: u32 = 0x50;
/// `_nv026212rm` accepts ports `0..=6`.
pub const AUX_PORTS: u32 = 7;

const DATA_WR: u32 = 0x00; // 0xd930..0xd93c
const DATA_RD: u32 = 0x10; // 0xd940..0xd94c
const ADDR: u32 = 0x20; // 0xd950
const CTL: u32 = 0x24; // 0xd954
const STAT: u32 = 0x28; // 0xd958
const OWN: u32 = 0x38; // 0xd968
const SETTLE: u32 = 0x3c; // 0xd96c

/// Global HPD / arbitration masks read before the acquire.
const GLOBAL_DC60: u32 = 0xdc60;
const GLOBAL_DC68: u32 = 0xdc68;

/// Hybrid pad mode (`0xd970 + pad * 0x50`, AUX mode when `& 0xc003 == 2`) and power
/// (`0xd97c + pad * 0x50`, bit 0 = power down) registers.
const PAD_MODE_BASE: u32 = 0xd970;
const PAD_PWR_BASE: u32 = 0xd97c;
const PAD_STRIDE: u32 = 0x50;
const PAD_MODE_MASK: u32 = 0xc003;
const PAD_MODE_AUX: u32 = 0x2;
const PAD_PWR_DOWN: u32 = 1 << 0;

const CTL_STROBE: u32 = 1 << 31;
const CTL_START: u32 = 1 << 16;
/// Bits stock keeps from the AUXCTL read-back: `& 0xffff0f00` after setting bit 8 from the
/// address-only flag, i.e. bits 31:16 and 11:9.
const CTL_KEEP: u32 = 0xffff_0e00;

const STAT_READY: u32 = 1 << 28;
const STAT_BUSY_SHIFT: u32 = 20;
const STAT_REPLY_SHIFT: u32 = 16;
const STAT_ERR_SHIFT: u32 = 8;
const STAT_COUNT_MASK: u32 = 0xff;

const OWN_RELEASED: u32 = 1 << 16;
/// Minimum acquire settle time, `max(0xd96c, 0x190)` us.
const SETTLE_MIN_US: u32 = 0x190;
/// Upper bound on the acquire settle time. Stock takes `0xd96c` as read; here a bad readback
/// cannot stretch the wait (it runs with the KMS commit lock held) past the 40 ms the
/// transaction itself may take.
const SETTLE_MAX_US: u32 = START_TIMEOUT_US;
/// TRANSACTREQ completion wait, `_nv013216rm` 0x9c40 seed.
const START_TIMEOUT_US: u32 = 40_000;
const POLL_STEP_US: u32 = 10;
/// DEFER retry counter initialised to 2 (`[D]` 0x9bea44), `_nv049598rm(0x190)` apart.
const DEFER_RETRIES: u32 = 2;
const DEFER_DELAY_US: u32 = 400;

/// AUXSTAT[19:16] reply codes; the numbering is the DP wire reply and equals
/// `NV0073_CTRL_DP_AUXCH_REPLYTYPE_*` (0 ACK, 1 NACK, 2 DEFER, 4 I2C NACK, 8 I2C DEFER).
pub const REPLY_ACK: u32 = 0x0;
pub const REPLY_AUX_DEFER: u32 = 0x2;
pub const REPLY_I2C_DEFER: u32 = 0x8;

/// DisplayPort AUX request nibbles (DP 1.2 section 2.7) as stock passes them in `param_5`.
pub mod wire {
    pub const I2C_WRITE: u32 = 0x0;
    pub const I2C_READ: u32 = 0x1;
    pub const I2C_WRITE_STATUS: u32 = 0x2;
    pub const I2C_MOT: u32 = 0x4;
    pub const NATIVE_WRITE: u32 = 0x8;
    pub const NATIVE_READ: u32 = 0x9;
}

/// `_nv026154rm` (write) validity mask: nibbles {0, 2, 4, 6, 8}.
const WRITE_NIBBLES: u32 = 0x155;
/// `_nv026138rm` (read) validity mask: nibbles {1, 5, 9}.
const READ_NIBBLES: u32 = 0x222;

/// Maximum AUX payload (four DATA dwords).
pub const AUX_MAX_BYTES: usize = 16;

/// The AUXCTL request field, the one place that encodes it.
///
/// `[D]` (`_nv026154rm` write / `_nv026138rm` read, both build it the same way):
/// bits 15:12 = the full DP wire request nibble (`param_5 << 12`, the read/write direction
/// is the nibble's low bit: 9 native read, 8 native write, 1 I2C read, 0 I2C write, `| 4`
/// MOT); bit 8 = ADDRESS-ONLY (`param_4`, a zero-length transaction); bits 7:0 = length - 1
/// (0 for address-only). `[D]` concrete values: native 16-byte read `0x900f` (strobe
/// `0x8000_900f`, start `0x0001_900f`), native write `0x800(N-1)`, address-only write probe
/// `0x8100`. `[O]` A GP106 agrees (EDID with `0x4000` / `0x500f` / `0x1100`); a DPCD read sent
/// as `0x800f` (a native write) is NACKed and as `0x810f` (address-only) returns no data.
pub const fn auxctl_request(nibble: u32, addr_only: bool, len: usize) -> u32 {
    let size = if addr_only || len == 0 {
        0
    } else {
        ((len - 1) as u32) & 0xff
    };
    ((nibble & 0xf) << 12) | if addr_only { 1 << 8 } else { 0 } | size
}

/// Why an AUX transaction did not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxError {
    /// Bad port, pad, nibble or length (stock `0x25`).
    InvalidArgument,
    /// The hybrid pad is not in AUX mode (`0xd970 + pad * 0x50 & 0xc003 != 2`).
    PadNotAux,
    /// AUXSTAT bit 28 clear: no sink / not ready (stock `0xffff`).
    NotReady,
    /// AUXSTAT[23:20] did not go idle within the settle time after the acquire (`0x65`).
    AcquireTimeout,
    /// AUXCTL bit 16 still set after 40 ms (`0x65`).
    NoCompletion,
    /// DEFER retries exhausted; carries the last reply nibble (`0x65`).
    Defer(u32),
    /// AUXSTAT[11:8] error flags set; carries the raw AUXSTAT.
    HwError(u32),
    /// A BAR0 access failed.
    Io,
}

impl AuxError {
    /// The `NV0073_CTRL_CMD_DP_AUXCH_CTRL` status for this error.
    pub const fn nv_status(&self) -> u32 {
        match self {
            Self::InvalidArgument | Self::PadNotAux => NV_ERR_INVALID_ARGUMENT,
            Self::AcquireTimeout | Self::NoCompletion | Self::Defer(_) => NV_ERR_TIMEOUT,
            Self::NotReady | Self::HwError(_) | Self::Io => NV_ERR_GENERIC,
        }
    }

    /// The `replyType` reported with this error (`NV0073_CTRL_DP_AUXCH_REPLYTYPE_*`).
    pub const fn reply_type(&self) -> u32 {
        match self {
            Self::Defer(reply) => *reply,
            // NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT.
            _ => 0x3,
        }
    }
}

/// A completed AUX transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuxDone {
    /// AUXSTAT[19:16]: 0 ACK, 1 NACK, 4 I2C NACK.
    pub reply: u32,
    /// AUXSTAT[7:0] clamped to the requested length.
    pub count: usize,
}

#[inline]
const fn reg(port: u32, off: u32) -> u32 {
    AUX_BASE + port * AUX_STRIDE + off
}

fn rd<R: RegisterIo>(regs: &mut R, off: u32) -> Result<u32, AuxError> {
    regs.read32(off).map_err(|_| AuxError::Io)
}

fn wr<R: RegisterIo>(regs: &mut R, off: u32, val: u32) -> Result<(), AuxError> {
    regs.write32(off, val).map_err(|_| AuxError::Io)
}

/// AUXSTAT bit 28 (ready / HPD): the gate every transaction checks first.
/// A read only.
pub fn sink_present<R: RegisterIo>(regs: &mut R, port: u32) -> bool {
    port < AUX_PORTS && matches!(regs.read32(reg(port, STAT)), Ok(v) if v & STAT_READY != 0)
}

/// Pad power held for a burst of AUX transactions on one hybrid pad.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuxPad {
    pad: u32,
    powered_up: bool,
}

impl AuxPad {
    /// Checks that `pad` is in AUX mode and powers it up (`_nv026326rm(on=1)`: clear
    /// `0xd97c + pad * 0x50` bit 0 if it is set). Call [`AuxPad::restore`] afterwards.
    pub fn power_up<R: RegisterIo>(regs: &mut R, pad: u32) -> Result<Self, AuxError> {
        if pad >= AUX_PORTS {
            return Err(AuxError::InvalidArgument);
        }
        let mode = rd(regs, PAD_MODE_BASE + pad * PAD_STRIDE)?;
        if mode & PAD_MODE_MASK != PAD_MODE_AUX {
            return Err(AuxError::PadNotAux);
        }
        let pwr_reg = PAD_PWR_BASE + pad * PAD_STRIDE;
        let pwr = rd(regs, pwr_reg)?;
        let powered_up = pwr & PAD_PWR_DOWN != 0;
        if powered_up {
            wr(regs, pwr_reg, pwr & !PAD_PWR_DOWN)?;
        }
        Ok(Self { pad, powered_up })
    }

    /// Powers the pad back down if [`AuxPad::power_up`] powered it up, unless `keep` (a DP
    /// output is active on it) (`_nv026326rm(on=0)`: set bit 0).
    pub fn restore<R: RegisterIo>(self, regs: &mut R, keep: bool) {
        if !self.powered_up || keep {
            return;
        }
        let pwr_reg = PAD_PWR_BASE + self.pad * PAD_STRIDE;
        if let Ok(pwr) = regs.read32(pwr_reg) {
            let _ = regs.write32(pwr_reg, pwr | PAD_PWR_DOWN);
        }
    }
}

/// `_nv026228rm(.., 0)`: clear `0xd968` bit 16, then wait for AUXSTAT[23:20] == 0.
fn acquire<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    port: u32,
    delay_us: &mut D,
) -> Result<(), AuxError> {
    let own = rd(regs, reg(port, OWN))?;
    wr(regs, reg(port, OWN), own & !OWN_RELEASED)?;
    let settle = rd(regs, reg(port, SETTLE))?;
    if is_pri_fault_word(settle) {
        return Err(AuxError::Io);
    }
    let settle = settle.clamp(SETTLE_MIN_US, SETTLE_MAX_US);
    let mut waited = 0u32;
    loop {
        let stat = rd(regs, reg(port, STAT))?;
        if is_pri_fault_word(stat) {
            return Err(AuxError::Io);
        }
        if (stat >> STAT_BUSY_SHIFT) & 0xf == 0 {
            return Ok(());
        }
        if waited >= settle {
            return Err(AuxError::AcquireTimeout);
        }
        delay_us(POLL_STEP_US);
        waited += POLL_STEP_US;
    }
}

/// `_nv026228rm(.., 1)`: set `0xd968` bit 16. `Err(Io)` when OWN could not be read or written,
/// so the channel may still be held.
fn release<R: RegisterIo>(regs: &mut R, port: u32) -> Result<(), AuxError> {
    let own = rd(regs, reg(port, OWN))?;
    wr(regs, reg(port, OWN), own | OWN_RELEASED)
}

fn strobe<R: RegisterIo>(regs: &mut R, port: u32, ctl: u32) -> Result<(), AuxError> {
    wr(regs, reg(port, CTL), ctl | CTL_STROBE)?;
    wr(regs, reg(port, CTL), ctl & !CTL_STROBE)
}

/// One request as the two stock entry points pass it.
#[derive(Clone, Copy)]
struct Request<'a> {
    port: u32,
    nibble: u32,
    addr: u32,
    /// Bytes requested (`1..=16`), 0 for address-only.
    len: usize,
    addr_only: bool,
    /// Write payload (`_nv026154rm` only).
    wdata: Option<&'a [u8]>,
}

/// Starts the composed request and decodes AUXSTAT, retrying DEFER replies. On ACK of a
/// read the DATA_RD dwords are copied before the closing strobe (the order observed on GP106).
/// `started` is set once the start (AUXCTL bit 16) is written, even when that write reports a
/// failure: from then on the request may have reached the sink.
fn run<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    port: u32,
    ctl: u32,
    len: usize,
    rdata: Option<&mut [u8; AUX_MAX_BYTES]>,
    delay_us: &mut D,
    started: &mut bool,
) -> Result<AuxDone, AuxError> {
    strobe(regs, port, ctl)?;
    let mut defers_left = DEFER_RETRIES;
    loop {
        *started = true;
        wr(regs, reg(port, CTL), ctl | CTL_START)?;
        let mut waited = 0u32;
        while rd(regs, reg(port, CTL))? & CTL_START != 0 {
            if waited >= START_TIMEOUT_US {
                return Err(AuxError::NoCompletion);
            }
            delay_us(POLL_STEP_US);
            waited += POLL_STEP_US;
        }
        let stat = rd(regs, reg(port, STAT))?;
        let reply = (stat >> STAT_REPLY_SHIFT) & 0xf;
        if reply == REPLY_AUX_DEFER || reply == REPLY_I2C_DEFER {
            if defers_left == 0 {
                return Err(AuxError::Defer(reply));
            }
            defers_left -= 1;
            delay_us(DEFER_DELAY_US);
            strobe(regs, port, ctl)?;
            continue;
        }
        if (stat >> STAT_ERR_SHIFT) & 0xf != 0 {
            wr(regs, reg(port, STAT), stat)?;
            return Err(AuxError::HwError(stat));
        }
        let count = ((stat & STAT_COUNT_MASK) as usize).min(len);
        if let Some(out) = rdata {
            idx::zero(out);
            if reply == REPLY_ACK && count > 0 {
                let mut j = 0u32;
                while j < 4 {
                    let v = rd(regs, reg(port, DATA_RD + j * 4))?;
                    idx::put_u32(out, (j * 4) as usize, v);
                    j += 1;
                }
            }
        }
        strobe(regs, port, ctl)?;
        return Ok(AuxDone { reply, count });
    }
}

/// ADDR, DATA_WR, AUXCTL compose and run, between the acquire and the release.
fn transact_acquired<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    req: Request<'_>,
    rdata: Option<&mut [u8; AUX_MAX_BYTES]>,
    delay_us: &mut D,
    started: &mut bool,
) -> Result<AuxDone, AuxError> {
    let port = req.port;
    wr(regs, reg(port, ADDR), req.addr)?;
    if let Some(data) = req.wdata {
        let mut buf = [0u8; AUX_MAX_BYTES];
        let n = data.len().min(AUX_MAX_BYTES);
        idx::copy(&mut buf[..n], &data[..n]);
        let mut j = 0u32;
        while j < 4 {
            wr(
                regs,
                reg(port, DATA_WR + j * 4),
                idx::u32(&buf, (j * 4) as usize),
            )?;
            j += 1;
        }
    }
    let cur = rd(regs, reg(port, CTL))?;
    let ctl = (cur & CTL_KEEP & !CTL_STROBE) | auxctl_request(req.nibble, req.addr_only, req.len);
    run(regs, port, ctl, req.len, rdata, delay_us, started)
}

/// One transaction with stock's gate / acquire / release framing. `started` tells, also on an
/// error, whether the request went out (see [`run`]); a failure of the gate read, the acquire
/// or the request setup leaves it clear.
fn transact<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    req: Request<'_>,
    rdata: Option<&mut [u8; AUX_MAX_BYTES]>,
    delay_us: &mut D,
    started: &mut bool,
) -> Result<AuxDone, AuxError> {
    *started = false;
    let port = req.port;
    if rd(regs, reg(port, STAT))? & STAT_READY == 0 {
        return Err(AuxError::NotReady);
    }
    let _ = rd(regs, GLOBAL_DC60)?;
    let _ = rd(regs, GLOBAL_DC68)?;
    let res = match acquire(regs, port, &mut *delay_us) {
        Ok(()) => transact_acquired(regs, req, rdata, delay_us, started),
        Err(e) => Err(e),
    };
    // Released after a partial acquire too; an earlier error wins, but a transfer that
    // completed is not reported as a success while OWN may still be held.
    let released = release(regs, port);
    let done = res?;
    released.map(|()| done)
}

/// `_nv026138rm`: a read request (`nibble` in {1, 5, 9}) of `len` bytes (`1..=16`) from
/// `addr`; the reply bytes land in `out[..count]`.
pub fn aux_read<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    port: u32,
    nibble: u32,
    addr: u32,
    len: usize,
    out: &mut [u8; AUX_MAX_BYTES],
    delay_us: &mut D,
) -> Result<AuxDone, AuxError> {
    if port >= AUX_PORTS
        || nibble > 9
        || (1u32 << nibble) & READ_NIBBLES == 0
        || !(1..=AUX_MAX_BYTES).contains(&len)
    {
        return Err(AuxError::InvalidArgument);
    }
    let req = Request {
        port,
        nibble,
        addr,
        len,
        addr_only: false,
        wdata: None,
    };
    transact(regs, req, Some(out), delay_us, &mut false)
}

/// `_nv026138rm` address-only branch: a zero-length I2C read request (`nibble` 1 or 5,
/// stock requires `nibble & 8 == 0` and length 0 here), e.g. the I2C stop `0x1100`.
pub fn aux_read_addr_only<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    port: u32,
    nibble: u32,
    addr: u32,
    delay_us: &mut D,
) -> Result<AuxDone, AuxError> {
    if port >= AUX_PORTS || nibble > 9 || (1u32 << nibble) & READ_NIBBLES == 0 || nibble & 0x8 != 0
    {
        return Err(AuxError::InvalidArgument);
    }
    let req = Request {
        port,
        nibble,
        addr,
        len: 0,
        addr_only: true,
        wdata: None,
    };
    transact(regs, req, None, delay_us, &mut false)
}

/// `_nv026154rm`: a write request (`nibble` in {0, 2, 4, 6, 8}) of `data` (`1..=16` bytes) to
/// `addr`, or an address-only request when `addr_only` (then `data` is ignored).
pub fn aux_write<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    port: u32,
    nibble: u32,
    addr: u32,
    data: &[u8],
    addr_only: bool,
    delay_us: &mut D,
) -> Result<AuxDone, AuxError> {
    aux_write_started(
        regs, port, nibble, addr, data, addr_only, delay_us, &mut false,
    )
}

/// [`aux_write`] that also tells, on an error too, whether the request went out (`started`):
/// only then may an I2C transaction with MOT set be open on the sink.
#[allow(clippy::too_many_arguments)]
fn aux_write_started<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    port: u32,
    nibble: u32,
    addr: u32,
    data: &[u8],
    addr_only: bool,
    delay_us: &mut D,
    started: &mut bool,
) -> Result<AuxDone, AuxError> {
    *started = false;
    let len = if addr_only { 0 } else { data.len() };
    if port >= AUX_PORTS
        || nibble > 8
        || (1u32 << nibble) & WRITE_NIBBLES == 0
        || (!addr_only && !(1..=AUX_MAX_BYTES).contains(&len))
    {
        return Err(AuxError::InvalidArgument);
    }
    let wdata = if addr_only { None } else { Some(data) };
    let req = Request {
        port,
        nibble,
        addr,
        len,
        addr_only,
        wdata,
    };
    transact(regs, req, None, delay_us, started)
}

/// Maps an `NV0073_CTRL_DP_AUXCH_CTRL` `cmd` (580.196.07 `ctrl0073dp.h`: `TYPE` bit 3 native,
/// `I2C_MOT` bit 2, `REQ_TYPE` bits 1:0 = 0 write, 1 read, 2 write-status) to the DP wire
/// request nibble. Native requests ignore MOT; a native write-status does not exist.
pub const fn wire_nibble(cmd: u32) -> Option<u32> {
    let req = cmd & 0x3;
    if cmd & (1 << 3) != 0 {
        match req {
            0 => Some(wire::NATIVE_WRITE),
            1 => Some(wire::NATIVE_READ),
            _ => None,
        }
    } else {
        let mot = if cmd & (1 << 2) != 0 {
            wire::I2C_MOT
        } else {
            0
        };
        match req {
            0 => Some(wire::I2C_WRITE | mot),
            1 => Some(wire::I2C_READ | mot),
            2 => Some(wire::I2C_WRITE_STATUS | mot),
            _ => None,
        }
    }
}

/// True for read nibbles (the DP wire nibble's low bit).
#[inline]
pub const fn is_read_nibble(nibble: u32) -> bool {
    nibble & 1 != 0
}

/// Reads one 128-byte EDID block at `offset` (0x00 or 0x80) over I2C-over-AUX at 0x50 into
/// `out`: a MOT write of the offset byte (`0x4000`), 16-byte MOT reads (`0x500f`) until 128
/// bytes are in, then an address-only I2C read without MOT (`0x1100`) as the stop.
/// Short replies continue from the next byte; a zero-byte reply counts as a failed attempt.
pub fn read_edid_block<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    port: u32,
    offset: u8,
    out: &mut [u8],
    delay_us: &mut D,
) -> Result<(), AuxError> {
    const EDID_I2C_ADDR: u32 = 0x50;
    const BLOCK: usize = 128;
    if out.len() < BLOCK {
        return Err(AuxError::InvalidArgument);
    }
    let mut started = false;
    let mut res = match aux_write_started(
        regs,
        port,
        wire::I2C_WRITE | wire::I2C_MOT,
        EDID_I2C_ADDR,
        &[offset],
        false,
        &mut *delay_us,
        &mut started,
    ) {
        // An I2C write ACK carries the count of bytes the sink took (AUXSTAT[7:0]: 1 for
        // this write on a GTX 1060): with fewer, the offset was not set and the reads would
        // continue from the old cursor.
        Ok(w) if w.reply == REPLY_ACK && w.count == 1 => Ok(()),
        Ok(w) => Err(AuxError::HwError(
            (w.reply << STAT_REPLY_SHIFT) | w.count as u32,
        )),
        // Failed before the start (argument, gate, acquire, setup, or an I/O error on the
        // way there): no I2C transaction to end.
        Err(e) if !started => return Err(e),
        // The write may have reached the sink (e.g. ACKed, then the closing strobe failed):
        // it still gets the STOP below.
        Err(e) => Err(e),
    };
    let mut got = 0usize;
    let mut misses = 0u32;
    let mut chunk = [0u8; AUX_MAX_BYTES];
    while res.is_ok() && got < BLOCK {
        let want = (BLOCK - got).min(AUX_MAX_BYTES);
        match aux_read(
            regs,
            port,
            wire::I2C_READ | wire::I2C_MOT,
            EDID_I2C_ADDR,
            want,
            &mut chunk,
            &mut *delay_us,
        ) {
            Ok(d) if d.reply == REPLY_ACK && d.count > 0 => {
                idx::copy(&mut out[got..got + d.count], &chunk[..d.count]);
                got += d.count;
            }
            Ok(d) if d.reply == REPLY_ACK && misses < 8 => misses += 1,
            Ok(d) => res = Err(AuxError::HwError(d.reply << STAT_REPLY_SHIFT)),
            Err(e) => res = Err(e),
        }
    }
    // Always end the I2C transaction (MOT clear), even after a failure.
    let stop = aux_read_addr_only(regs, port, wire::I2C_READ, EDID_I2C_ADDR, &mut *delay_us);
    res?;
    match stop {
        Ok(d) if d.reply == REPLY_ACK => Ok(()),
        Ok(d) => Err(AuxError::HwError(d.reply << STAT_REPLY_SHIFT)),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[path = "gp10x_aux_tests.rs"]
pub(crate) mod tests;
