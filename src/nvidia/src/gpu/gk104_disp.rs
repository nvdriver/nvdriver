//! Kepler GK104 GF119/GK104 DisplayPort AUX engine (`0x00e4c0`, stride `0x50`)
//! and EVO v2.1 (`0x9170`) head vblank IRQ & quiesce helpers.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Follows MIT-licensed `nouveau` `subdev/i2c/auxg94.c`, `subdev/i2c/padg94.c`,
//! and `engine/disp/gf119.c`. Reuses [`super::bar0_poll::read32_checked`] for
//! control/status register reads and [`super::evo_pushbuf::irq_regs`] for shared
//! EVO supervisor interrupt offsets.

use nv_rs_abi::NvStatus;

use crate::le;
use crate::rmapi::status::{INVALID_DATA, INVALID_STATE, OBJECT_NOT_FOUND, TIMEOUT};

use super::bar0_poll::read32_checked;
use super::evo_pushbuf::{irq_regs, EVO_MAX_HEADS};
use super::registers::RegisterIo;

// ---------------------------------------------------------------------------
// 1. Kepler GF119/GK104 PMGR DisplayPort AUX registers (0x00e4c0 + port*0x50)
// ---------------------------------------------------------------------------

/// Number of GF119/GK104 PMGR DisplayPort AUX ports (`0..4`).
pub const GK104_AUX_PORTS: u8 = 4;

pub const NV_PMGR_DP_AUX_BASE_GK104: u32 = 0x0000_e4c0;
pub const NV_PMGR_DP_AUX_STRIDE_GK104: u32 = 0x50;
pub const GK104_AUX_DATA_OUT_0: u32 = 0x00;
pub const GK104_AUX_DATA_IN_0: u32 = 0x10;
pub const GK104_AUX_ADDR: u32 = 0x20;
pub const GK104_AUX_CTL: u32 = 0x24;
pub const GK104_AUX_STAT: u32 = 0x28;
pub const GK104_AUX_HYBRID_PADCTL: u32 = 0x40;
pub const GK104_AUX_HYBRID_SPARE: u32 = 0x4c;

pub const GK104_AUX_CTL_TRANSACTREQ: u32 = 1 << 16;
pub const GK104_AUX_CTL_RESET: u32 = 1 << 31;
pub const GK104_AUX_STAT_HPD_PLUGGED: u32 = 1 << 28;
/// Reply code in `AUX_STAT` bits `[19:16]`: zero is ACK (`auxg94.c`).
pub const GK104_AUX_STAT_REPLY_MASK: u32 = 0x000f_0000;
pub const GK104_AUX_STAT_REPLY_ACK: u32 = 0;
/// Timeout (bit 8) and transfer errors (bits `[11:9]`).
pub const GK104_AUX_STAT_ERROR_MASK: u32 = 0x0000_0f00;

const GK104_AUX_CTL_OWN_REQUEST: u32 = 0x0010_0000;
const GK104_AUX_CTL_OWN_REPLY: u32 = 0x0100_0000;
const GK104_AUX_CTL_OWN_MASK: u32 = 0x0030_0000;
const GK104_AUX_CTL_OWN_REPLY_MASK: u32 = 0x0300_0000;
/// `CTL` bits that describe one request: command, size, start.
const GK104_AUX_CTL_REQUEST_MASK: u32 = 0x0001_f1ff;
/// Hybrid pad mode field and its AUX value (`padg94.c`).
const GK104_AUX_PAD_MODE_MASK: u32 = 0x0000_c003;
const GK104_AUX_PAD_MODE_AUX: u32 = 0x0000_0002;

pub const DP_AUX_CMD_I2C_READ: u8 = 0x1;
pub const DP_AUX_CMD_I2C_WRITE_MOT: u8 = 0x4;
pub const DP_AUX_CMD_I2C_READ_MOT: u8 = 0x5;
pub const DP_AUX_CMD_NATIVE_WRITE: u8 = 0x8;
pub const DP_AUX_CMD_NATIVE_READ: u8 = 0x9;

// ---------------------------------------------------------------------------
// 2. Kepler EVO v2.1 (0x9170) head vblank IRQ & core-channel control registers
// ---------------------------------------------------------------------------

/// Head interrupt status (`+ head * 0x800`, W1C).
pub const NV_PDISP_DSI_RM_INTR_HEAD_BASE: u32 = 0x0061_00bc;
/// Head vblank interrupt enable (`+ head * 0x800`).
pub const NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE: u32 = 0x0061_00c0;
pub const NV_PDISP_HEAD_STRIDE: u32 = 0x0800;
pub const PDISP_INTR_HEAD_VBLANK: u32 = 1 << 0;

/// EVO Core channel control (`0x610490`).
pub const NV_PDISP_CHNCTL_CORE: u32 = 0x0061_0490;

const CHNCTL_CORE_CONNECT: u32 = 0x0000_0010;
const CHNCTL_CORE_RUN: u32 = 0x0000_0003;
const CHNCTL_CORE_STATE: u32 = 0x001e_0000;

/// What [`quiesce_evo`] found enabled and turned off.
pub const EVO_QUIESCED_INTR: u32 = 1 << 0;
pub const EVO_QUIESCED_VBLANK: u32 = 1 << 1;
pub const EVO_QUIESCED_CORE: u32 = 1 << 2;

// ---------------------------------------------------------------------------
// 3. Kepler GF119/GK104 DisplayPort AUX operations
// ---------------------------------------------------------------------------

#[inline]
const fn aux_base(port: u8) -> u32 {
    NV_PMGR_DP_AUX_BASE_GK104 + (port as u32) * NV_PMGR_DP_AUX_STRIDE_GK104
}

/// Powers up the GF119/GK104 hybrid pad in DisplayPort AUX mode (`SPARE bit 0 = 0`,
/// `PADCTL bit 0 = 0 (AUX), bit 1 = 1 (AUX_INPUT_RCV)`).
pub fn aux_powerup(io: &mut impl RegisterIo, port: u8) -> Result<(), NvStatus> {
    if port >= GK104_AUX_PORTS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let b = aux_base(port);
    let spare = read32_checked(io, b + GK104_AUX_HYBRID_SPARE)?;
    io.write32(b + GK104_AUX_HYBRID_SPARE, spare & !1)?;
    let pad = read32_checked(io, b + GK104_AUX_HYBRID_PADCTL)?;
    io.write32(
        b + GK104_AUX_HYBRID_PADCTL,
        (pad & !GK104_AUX_PAD_MODE_MASK) | GK104_AUX_PAD_MODE_AUX,
    )
}

/// Returns `true` if the DisplayPort sink on `port` (`0..4`) asserts HPD (`AUX_STAT bit 28`).
pub fn aux_hpd_plugged(io: &mut impl RegisterIo, port: u8) -> Result<bool, NvStatus> {
    if port >= GK104_AUX_PORTS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let stat = read32_checked(io, aux_base(port) + GK104_AUX_STAT)?;
    Ok((stat & GK104_AUX_STAT_HPD_PLUGGED) != 0)
}

/// Releases AUX channel ownership request and transaction-start bits.
fn aux_release(io: &mut impl RegisterIo, b: u32) -> Result<(), NvStatus> {
    let ctl = read32_checked(io, b + GK104_AUX_CTL)?;
    io.write32(
        b + GK104_AUX_CTL,
        ctl & !(GK104_AUX_CTL_OWN_MASK | GK104_AUX_CTL_TRANSACTREQ),
    )
}

/// Takes the AUX channel from hardware/firmware (`nouveau` `g94_i2c_aux_init`).
fn aux_acquire(io: &mut impl RegisterIo, b: u32) -> Result<(), NvStatus> {
    let ctl = read32_checked(io, b + GK104_AUX_CTL)?;
    io.write32(
        b + GK104_AUX_CTL,
        (ctl & !GK104_AUX_CTL_OWN_MASK) | GK104_AUX_CTL_OWN_REQUEST,
    )?;
    for _ in 0..4096 {
        let cur = read32_checked(io, b + GK104_AUX_CTL)?;
        if (cur & GK104_AUX_CTL_OWN_REPLY_MASK) == GK104_AUX_CTL_OWN_REPLY {
            return Ok(());
        }
    }
    let _ = aux_release(io, b);
    Err(TIMEOUT)
}

/// Executes a single 1..=16-byte Kepler DP AUX transaction (native or I2C-over-AUX).
///
/// Exactly one of `write_data` or `read_out` must be non-empty. Always attempts to
/// release AUX ownership after acquisition, preserving any earlier request error.
pub fn aux_xfer(
    io: &mut impl RegisterIo,
    port: u8,
    cmd: u8,
    addr: u32,
    write_data: &[u8],
    read_out: &mut [u8],
) -> Result<u32, NvStatus> {
    let both_empty = write_data.is_empty() && read_out.is_empty();
    let both_non_empty = !write_data.is_empty() && !read_out.is_empty();
    if port >= GK104_AUX_PORTS
        || cmd > 0xf
        || addr >= (1 << 20)
        || write_data.len() > 16
        || read_out.len() > 16
        || both_empty
        || both_non_empty
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let len = if !write_data.is_empty() {
        write_data.len()
    } else {
        read_out.len()
    };
    let b = aux_base(port);
    aux_acquire(io, b)?;
    let res = aux_request(io, b, cmd, addr, len, write_data, read_out);
    let rel = aux_release(io, b);
    match res {
        Ok(stat) => {
            rel?;
            Ok(stat)
        }
        Err(err) => Err(err),
    }
}

fn aux_request(
    io: &mut impl RegisterIo,
    b: u32,
    cmd: u8,
    addr: u32,
    len: usize,
    write_data: &[u8],
    read_out: &mut [u8],
) -> Result<u32, NvStatus> {
    if !write_data.is_empty() {
        let mut idx = 0usize;
        while idx < write_data.len() {
            io.write32(
                b + GK104_AUX_DATA_OUT_0 + (idx as u32),
                le::u32(write_data, idx),
            )?;
            idx += 4;
        }
    }

    io.write32(b + GK104_AUX_ADDR, addr)?;
    let owned = read32_checked(io, b + GK104_AUX_CTL)? & !GK104_AUX_CTL_REQUEST_MASK;
    let ctrl = owned | ((u32::from(cmd) & 0xf) << 12) | (((len as u32) - 1) & 0xf);
    io.write32(b + GK104_AUX_CTL, ctrl | GK104_AUX_CTL_RESET)?;
    io.write32(b + GK104_AUX_CTL, ctrl)?;
    io.write32(b + GK104_AUX_CTL, ctrl | GK104_AUX_CTL_TRANSACTREQ)?;

    let mut done = false;
    for _ in 0..4096 {
        let c = read32_checked(io, b + GK104_AUX_CTL)?;
        if (c & GK104_AUX_CTL_TRANSACTREQ) == 0 {
            done = true;
            break;
        }
    }
    if !done {
        return Err(TIMEOUT);
    }

    let stat = read32_checked(io, b + GK104_AUX_STAT)?;
    if (stat & GK104_AUX_STAT_ERROR_MASK) != 0 {
        return Err(TIMEOUT);
    }

    if !read_out.is_empty() {
        let mut idx = 0usize;
        while idx < read_out.len() {
            // Payload words are raw monitor EDID/DPCD bytes and may legitimately
            // match `0xffff_ffff` or `0xbad?_????`, so do not PRI-filter `DATA_IN`.
            let w = io.read32(b + GK104_AUX_DATA_IN_0 + (idx as u32))?;
            // `le` has no store for a partial trailing word; `copy` stops at the end.
            le::idx::copy(&mut read_out[idx..], &w.to_le_bytes());
            idx += 4;
        }
    }

    Ok(stat)
}

/// Repeats an AUX transaction up to `attempts` times on non-ACK replies (NACK/DEFER),
/// while propagating hard transport/PRI/timeout errors immediately.
fn aux_xfer_ack_retry(
    io: &mut impl RegisterIo,
    port: u8,
    cmd: u8,
    addr: u32,
    write_data: &[u8],
    read_out: &mut [u8],
    attempts: usize,
) -> Result<(), NvStatus> {
    for _ in 0..attempts {
        let stat = aux_xfer(io, port, cmd, addr, write_data, read_out)?;
        if (stat & GK104_AUX_STAT_REPLY_MASK) == GK104_AUX_STAT_REPLY_ACK {
            return Ok(());
        }
    }
    Err(INVALID_DATA)
}

/// Reads 1..=16 bytes of DPCD register space on Kepler AUX `port`.
pub fn aux_dpcd_read(
    io: &mut impl RegisterIo,
    port: u8,
    dpcd_addr: u32,
    out: &mut [u8],
) -> Result<usize, NvStatus> {
    aux_xfer_ack_retry(io, port, DP_AUX_CMD_NATIVE_READ, dpcd_addr, &[], out, 8)?;
    Ok(out.len())
}

/// Writes 1..=16 bytes of DPCD register space on Kepler AUX `port`.
pub fn aux_dpcd_write(
    io: &mut impl RegisterIo,
    port: u8,
    dpcd_addr: u32,
    data: &[u8],
) -> Result<usize, NvStatus> {
    aux_xfer_ack_retry(
        io,
        port,
        DP_AUX_CMD_NATIVE_WRITE,
        dpcd_addr,
        data,
        &mut [],
        8,
    )?;
    Ok(data.len())
}

fn read_edid_block(
    io: &mut impl RegisterIo,
    port: u8,
    start_offset: u8,
    block: &mut [u8; 128],
) -> Result<(), NvStatus> {
    aux_xfer_ack_retry(
        io,
        port,
        DP_AUX_CMD_I2C_WRITE_MOT,
        0x50,
        &[start_offset],
        &mut [],
        16,
    )?;
    let mut off = 0usize;
    while off < 128 {
        let cmd = if off == 112 {
            DP_AUX_CMD_I2C_READ
        } else {
            DP_AUX_CMD_I2C_READ_MOT
        };
        aux_xfer_ack_retry(io, port, cmd, 0x50, &[], &mut block[off..off + 16], 16)?;
        off += 16;
    }
    Ok(())
}

/// Reads a 128-byte (or 256-byte with 1 CTA/CEA extension) EDID over I2C-over-AUX (`0x50`).
///
/// Validates the 8-byte EDID 1.4 header (`00 ff ff ff ff ff ff 00`) and 8-bit checksum.
pub fn aux_read_edid(
    io: &mut impl RegisterIo,
    port: u8,
    out: &mut [u8; 256],
) -> Result<usize, NvStatus> {
    aux_powerup(io, port)?;
    if !aux_hpd_plugged(io, port)? {
        return Err(OBJECT_NOT_FOUND);
    }

    let mut base = [0u8; 128];
    read_edid_block(io, port, 0, &mut base)?;

    const EDID_HDR: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if base[0..8] != EDID_HDR || edid_checksum(&base) != 0 {
        return Err(INVALID_DATA);
    }
    le::idx::copy(&mut out[0..128], &base);

    // Read optional first extension block (bytes 128..256) if advertised.
    if base[126] >= 1 {
        let mut ext = [0u8; 128];
        match read_edid_block(io, port, 128, &mut ext) {
            Ok(()) if edid_checksum(&ext) == 0 => {
                le::idx::copy(&mut out[128..256], &ext);
                return Ok(256);
            }
            Err(err) if err == INVALID_STATE => return Err(err),
            _ => {}
        }
    }

    Ok(128)
}

const fn edid_checksum(block: &[u8]) -> u8 {
    let mut sum = 0u8;
    let mut i = 0usize;
    while i < block.len() {
        sum = sum.wrapping_add(block[i]);
        i += 1;
    }
    sum
}

// ---------------------------------------------------------------------------
// 4. Kepler EVO head vblank IRQ & engine quiesce helpers
// ---------------------------------------------------------------------------

/// Reads and clears any pending EVO head vblank interrupt bits (`0x6100bc + head * 0x800`).
/// Returns the 4-bit mask of heads whose vblank fired.
pub fn service_evo_vblank_irqs(io: &mut impl RegisterIo) -> Result<u8, NvStatus> {
    let mut fired = 0u8;
    for h in 0..EVO_MAX_HEADS {
        let reg = NV_PDISP_DSI_RM_INTR_HEAD_BASE + h * NV_PDISP_HEAD_STRIDE;
        let stat = read32_checked(io, reg)?;
        if (stat & PDISP_INTR_HEAD_VBLANK) != 0 {
            io.write32(reg, PDISP_INTR_HEAD_VBLANK)?;
            fired |= 1u8 << h;
        }
    }
    Ok(fired)
}

/// Arms or disarms EVO head vblank interrupt generation on `head` (`0..4`).
pub fn set_evo_head_vblank_irq(
    io: &mut impl RegisterIo,
    head: u8,
    enable: bool,
) -> Result<(), NvStatus> {
    if u32::from(head) >= EVO_MAX_HEADS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE + u32::from(head) * NV_PDISP_HEAD_STRIDE;
    let cur = read32_checked(io, reg)?;
    let next = if enable {
        cur | PDISP_INTR_HEAD_VBLANK
    } else {
        cur & !PDISP_INTR_HEAD_VBLANK
    };
    io.write32(reg, next)
}

/// Stops the display engine from interrupting and fetching methods before the
/// driver lets go of the card (`nouveau` `gf119_disp_fini` and `gf119_disp_core_fini`,
/// MIT). Writes only where something is enabled.
///
/// This does not detach a lit head; that requires a core-channel update and
/// supervisor handling. Returns `EVO_QUIESCED_*` bits.
pub fn quiesce_evo(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let mut found = 0;
    if read32_checked(io, irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV)? != 0 {
        io.write32(irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV, 0)?;
        found |= EVO_QUIESCED_INTR;
    }
    for head in 0..EVO_MAX_HEADS {
        let reg = NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE + head * NV_PDISP_HEAD_STRIDE;
        let enable = read32_checked(io, reg)?;
        if (enable & PDISP_INTR_HEAD_VBLANK) != 0 {
            io.write32(reg, enable & !PDISP_INTR_HEAD_VBLANK)?;
            found |= EVO_QUIESCED_VBLANK;
        }
    }
    let pending = read32_checked(io, irq_regs::NV_PDISP_DSI_RM_INTR_SV)? & irq_regs::SV_INTR_ALL;
    if pending != 0 {
        io.write32(irq_regs::NV_PDISP_DSI_RM_INTR_SV, pending)?;
    }

    let ctl = read32_checked(io, NV_PDISP_CHNCTL_CORE)?;
    if (ctl & (CHNCTL_CORE_CONNECT | CHNCTL_CORE_RUN)) != 0 {
        io.write32(NV_PDISP_CHNCTL_CORE, ctl & !CHNCTL_CORE_CONNECT)?;
        io.write32(
            NV_PDISP_CHNCTL_CORE,
            ctl & !(CHNCTL_CORE_CONNECT | CHNCTL_CORE_RUN),
        )?;
        let mut idle = false;
        for _ in 0..200_000 {
            if (read32_checked(io, NV_PDISP_CHNCTL_CORE)? & CHNCTL_CORE_STATE) == 0 {
                idle = true;
                break;
            }
        }
        if !idle {
            return Err(TIMEOUT);
        }
        found |= EVO_QUIESCED_CORE;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Display registers that log every write.
    struct MockPdisp {
        intr: u32,
        head_stat: [u32; 4],
        vblank_en: [u32; 4],
        pending: u32,
        ctl: u32,
        stuck: bool,
        writes: [(u32, u32); 12],
        count: usize,
    }

    impl MockPdisp {
        fn new(intr: u32, vblank1: u32, pending: u32, ctl: u32) -> Self {
            Self {
                intr,
                head_stat: [0; 4],
                vblank_en: [0, vblank1, 0, 0],
                pending,
                ctl,
                stuck: false,
                writes: [(0, 0); 12],
                count: 0,
            }
        }
    }

    impl RegisterIo for MockPdisp {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV => self.intr,
                irq_regs::NV_PDISP_DSI_RM_INTR_SV => self.pending,
                NV_PDISP_CHNCTL_CORE => self.ctl,
                0x0061_00bc => self.head_stat[0],
                0x0061_08bc => self.head_stat[1],
                0x0061_10bc => self.head_stat[2],
                0x0061_18bc => self.head_stat[3],
                0x0061_00c0 => self.vblank_en[0],
                0x0061_08c0 => self.vblank_en[1],
                0x0061_10c0 => self.vblank_en[2],
                0x0061_18c0 => self.vblank_en[3],
                _ => 0,
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes[self.count] = (offset, value);
            self.count += 1;
            if offset == NV_PDISP_CHNCTL_CORE {
                self.ctl = if self.stuck {
                    value
                } else {
                    value & !CHNCTL_CORE_STATE
                };
            }
            Ok(())
        }
    }

    #[test]
    fn quiesce_writes_nothing_on_an_idle_engine() {
        let mut io = MockPdisp::new(0, 0, 0, 0x4000_0000);
        assert_eq!(quiesce_evo(&mut io), Ok(0));
        assert_eq!(io.count, 0);
    }

    #[test]
    fn quiesce_stops_interrupts_then_the_core_channel() {
        // The core channel control value recorded on a K4200 under stock R470.
        let mut io = MockPdisp::new(0x307, 1, 2, 0x490a_009b);
        assert_eq!(
            quiesce_evo(&mut io),
            Ok(EVO_QUIESCED_INTR | EVO_QUIESCED_VBLANK | EVO_QUIESCED_CORE)
        );
        let expected = [
            (irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV, 0),
            (0x0061_08c0, 0),
            (irq_regs::NV_PDISP_DSI_RM_INTR_SV, 2),
            (NV_PDISP_CHNCTL_CORE, 0x490a_008b),
            (NV_PDISP_CHNCTL_CORE, 0x490a_0088),
        ];
        assert_eq!(io.count, expected.len());
        for (i, write) in expected.iter().enumerate() {
            assert_eq!(io.writes[i], *write, "write {i}");
        }
    }

    #[test]
    fn quiesce_reports_a_stuck_channel_and_an_unpowered_engine() {
        let mut io = MockPdisp::new(0, 0, 0, 0x000a_0013);
        io.stuck = true;
        assert_eq!(quiesce_evo(&mut io), Err(TIMEOUT));

        for bad in [0xbadf_1000, u32::MAX] {
            let mut io = MockPdisp::new(bad, 0, 0, 0);
            assert_eq!(quiesce_evo(&mut io), Err(INVALID_STATE));
            assert_eq!(io.count, 0);
        }
    }

    #[test]
    fn vblank_irq_service_and_arm_validate_head_and_pri_faults() {
        let mut io = MockPdisp::new(0, 0, 0, 0);
        io.head_stat[0] = PDISP_INTR_HEAD_VBLANK;
        io.head_stat[2] = PDISP_INTR_HEAD_VBLANK;
        assert_eq!(service_evo_vblank_irqs(&mut io), Ok(0b0101));
        assert_eq!(&io.writes[..io.count], [(0x0061_00bc, 1), (0x0061_10bc, 1)]);

        let mut io = MockPdisp::new(0, 0, 0, 0);
        assert_eq!(
            set_evo_head_vblank_irq(&mut io, 4, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        set_evo_head_vblank_irq(&mut io, 1, true).unwrap();
        assert_eq!(&io.writes[..io.count], [(0x0061_08c0, 1)]);

        let mut io = MockPdisp::new(0, 0xbadf_1100, 0, 0);
        assert_eq!(
            set_evo_head_vblank_irq(&mut io, 1, false),
            Err(INVALID_STATE)
        );
        assert_eq!(io.count, 0);
    }

    struct MockGk104Aux {
        edid: [u8; 256],
        edid_off: usize,
        dpcd_addr: u32,
        last_cmd: u8,
        data_in: [u32; 4],
        padctl: u32,
        spare: u32,
        ctl_read: u32,
        last_ctl_write: u32,
        stat: u32,
        hpd: bool,
        stat_override: Option<u32>,
        ctl_attempts: usize,
    }

    impl MockGk104Aux {
        fn new(edid: [u8; 256]) -> Self {
            Self {
                edid,
                edid_off: 0,
                dpcd_addr: 0,
                last_cmd: 0,
                data_in: [0; 4],
                padctl: 0x2462,
                spare: 1,
                ctl_read: GK104_AUX_CTL_OWN_REPLY,
                last_ctl_write: 0,
                stat: GK104_AUX_STAT_REPLY_ACK,
                hpd: true,
                stat_override: None,
                ctl_attempts: 0,
            }
        }
    }

    impl RegisterIo for MockGk104Aux {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let b = aux_base(1);
            match offset {
                x if x == b + GK104_AUX_HYBRID_PADCTL => Ok(self.padctl),
                x if x == b + GK104_AUX_HYBRID_SPARE => Ok(self.spare),
                x if x == b + GK104_AUX_CTL => Ok(self.ctl_read),
                x if x == b + GK104_AUX_STAT => {
                    if let Some(v) = self.stat_override {
                        return Ok(v);
                    }
                    let hpd = if self.hpd {
                        GK104_AUX_STAT_HPD_PLUGGED
                    } else {
                        0
                    };
                    Ok(hpd | self.stat)
                }
                x if x == b + GK104_AUX_DATA_IN_0 => Ok(self.data_in[0]),
                x if x == b + GK104_AUX_DATA_IN_0 + 4 => Ok(self.data_in[1]),
                x if x == b + GK104_AUX_DATA_IN_0 + 8 => Ok(self.data_in[2]),
                x if x == b + GK104_AUX_DATA_IN_0 + 12 => Ok(self.data_in[3]),
                _ => Ok(0),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            let b = aux_base(1);
            if offset == b + GK104_AUX_HYBRID_PADCTL {
                self.padctl = value;
            } else if offset == b + GK104_AUX_HYBRID_SPARE {
                self.spare = value;
            } else if offset == b + GK104_AUX_ADDR {
                self.dpcd_addr = value;
            } else if offset == b + GK104_AUX_DATA_OUT_0 {
                // Capture I2C offset byte written before TRANSACTREQ.
                self.edid_off = (value & 0xff) as usize;
            } else if offset == b + GK104_AUX_CTL {
                self.last_ctl_write = value;
                if (value & GK104_AUX_CTL_TRANSACTREQ) != 0 {
                    self.ctl_attempts += 1;
                    self.last_cmd = ((value >> 12) & 0xf) as u8;
                    if self.last_cmd == DP_AUX_CMD_I2C_READ_MOT
                        || self.last_cmd == DP_AUX_CMD_I2C_READ
                    {
                        for i in 0..4 {
                            let off = self.edid_off + i * 4;
                            self.data_in[i] = u32::from_le_bytes([
                                self.edid[off],
                                self.edid[off + 1],
                                self.edid[off + 2],
                                self.edid[off + 3],
                            ]);
                        }
                        self.edid_off = (self.edid_off + 16).min(240);
                    } else if self.last_cmd == DP_AUX_CMD_NATIVE_READ && self.dpcd_addr == 0 {
                        // Payload containing 0xffff_ffff must not trigger PRI filtering.
                        self.data_in[0] = u32::MAX;
                    }
                }
            }
            Ok(())
        }
    }

    #[test]
    fn aux_xfer_rejects_bad_args_and_releases_ownership_on_error() {
        let mut regs = MockGk104Aux::new([0u8; 256]);
        let mut buf = [0u8; 4];
        assert_eq!(
            aux_xfer(&mut regs, 4, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            aux_xfer(&mut regs, 1, 0x10, 0, &[], &mut buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut []),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_WRITE, 0, &[1], &mut buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(regs.ctl_attempts, 0);

        // Request timeout still releases ownership bits in AUX_CTL.
        regs.stat = 0x0100;
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut buf),
            Err(TIMEOUT)
        );
        assert_eq!(regs.last_ctl_write & GK104_AUX_CTL_OWN_MASK, 0);
    }

    #[test]
    fn kepler_aux_reads_mock_edid_and_rejects_nack_defer_and_pri_faults() {
        let mut edid = [0u8; 256];
        edid[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[54..56].copy_from_slice(&15400u16.to_le_bytes()); // 154 MHz
        edid[56] = (1920 & 0xff) as u8;
        edid[57] = (160 & 0xff) as u8;
        edid[58] = (((1920 >> 8) as u8) << 4) | ((160 >> 8) as u8);
        edid[59] = (1200 & 0xff) as u8;
        edid[60] = (35 & 0xff) as u8;
        edid[61] = (((1200 >> 8) as u8) << 4) | ((35 >> 8) as u8);
        edid[126] = 1; // advertise 1 extension block
        let csum0 = 0u8.wrapping_sub(edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b)));
        edid[127] = csum0;
        edid[128] = 0x02; // CTA extension tag
        edid[129] = 0x03;
        let csum1 = 0u8.wrapping_sub(edid[128..255].iter().fold(0u8, |a, &b| a.wrapping_add(b)));
        edid[255] = csum1;

        let mut regs = MockGk104Aux::new(edid);
        let mut out = [0u8; 256];
        let n = aux_read_edid(&mut regs, 1, &mut out).expect("EDID read");
        assert_eq!(n, 256);
        assert_eq!(regs.spare, 0);
        assert_eq!(regs.padctl & 3, 2); // AUX mode + RX enable
        let mode =
            crate::gpu::display_kms::parse_edid_preferred_mode(out[..128].try_into().unwrap())
                .expect("valid EDID");
        assert_eq!(mode.hactive, 1920);
        assert_eq!(mode.vactive, 1200);
        assert_eq!(mode.refresh_hz, 60);

        // DPCD payload of 0xffff_ffff must succeed without false PRI rejection.
        let mut dpcd = [0u8; 4];
        assert_eq!(aux_dpcd_read(&mut regs, 1, 0, &mut dpcd), Ok(4));
        assert_eq!(dpcd, [0xff; 4]);

        // Timeout, NACK, and defer must not be taken as data.
        for stat in [0x0100, 0x0200, 0x0001_0000, 0x0002_0000] {
            regs.stat = stat;
            assert!(
                aux_dpcd_read(&mut regs, 1, 0, &mut [0u8; 1]).is_err(),
                "{stat:#x}"
            );
        }

        // PRI fault on AUX_STAT fails closed immediately (no 16x retry storm).
        regs.ctl_attempts = 0;
        regs.stat_override = Some(0xbadf_1100);
        assert_eq!(
            aux_dpcd_read(&mut regs, 1, 0, &mut [0u8; 1]),
            Err(INVALID_STATE)
        );
        assert_eq!(regs.ctl_attempts, 1);
    }
}
