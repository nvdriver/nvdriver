//! Tegra194 `GV11B` host (PFIFO/PBDMA) power-on, from NVIDIA's GPL nvgpu driver (L4T R35.6.5)
//! `[nvgpu]`; stock RM 580 does not support `GV11B`.
//!
//! The bring-up levels leave `PMC_ENABLE` with only GR (and bit 30) set, so every host register
//! reads back as a PRI error (`0xbad0_da00`) until PFIFO is taken out of reset. nvgpu does this
//! in `gv11b_init_fifo_reset_enable_hw` (early init) and `gv11b_init_fifo_setup_hw`.
use nv_rs_abi::NvStatus;

use super::gr_golden::{Io, GENERIC};
use super::gv11b_gr::{read, rmw, status};

/// `mc_enable_r` (`hw_mc_gv11b.h`).
const MC_ENABLE: u32 = 0x0000_0200;
/// `mc_enable_pfifo_enabled_f`.
const MC_ENABLE_PFIFO: u32 = 0x0000_0100;
/// `MC_RESET_DELAY_US` / `MC_ENABLE_DELAY_US` (`include/nvgpu/mc.h`).
const MC_RESET_DELAY_US: u32 = 20;
const MC_ENABLE_DELAY_US: u32 = 20;
/// `proj_host_num_pbdma_v` (`hw_proj_gv11b.h`).
const HOST_NUM_PBDMA: u32 = 3;
/// `pbdma_timeout_r(i)` = `0x4012c + i * 0x2000`; `pbdma_timeout_period_max_f` (all ones).
const PBDMA_TIMEOUT_BASE: u32 = 0x0004_012c;
const PBDMA_STRIDE: u32 = 0x2000;
const PBDMA_TIMEOUT_PERIOD_MAX: u32 = u32::MAX;
/// `fifo_userd_writeback_r`, `fifo_userd_writeback_timer_f(timer_100us_v)` (timer field 7:0).
const FIFO_USERD_WRITEBACK: u32 = 0x0000_225c;
const FIFO_USERD_WRITEBACK_TIMER_MASK: u32 = 0xff;
const FIFO_USERD_WRITEBACK_TIMER_100US: u32 = 0x64;

/// PBDMA interrupt registers (`hw_pbdma_gv11b.h`), per PBDMA at `PBDMA_STRIDE`.
const PBDMA_INTR_0: u32 = 0x0004_0108;
const PBDMA_INTR_1: u32 = 0x0004_0148;
const PBDMA_INTR_EN_0: u32 = 0x0004_010c;
const PBDMA_INTR_EN_1: u32 = 0x0004_014c;
const PBDMA_INTR_STALL: u32 = 0x0004_013c;
const PBDMA_INTR_STALL_1: u32 = 0x0004_0140;
/// `pbdma_intr_stall_1_hce_illegal_op_enabled_f` (bug 2082123: masked).
const PBDMA_INTR_STALL_1_HCE_ILLEGAL_OP: u32 = 0x1;
/// `hw_fifo_gv11b.h`.
const FIFO_INTR_0: u32 = 0x0000_2100;
const FIFO_INTR_EN_0: u32 = 0x0000_2140;
const FIFO_INTR_EN_1: u32 = 0x0000_2528;
const FIFO_INTR_RUNLIST: u32 = 0x0000_2a00;
const FIFO_INTR_CTXSW_TIMEOUT: u32 = 0x0000_2a30;
const FIFO_ENG_CTXSW_TIMEOUT: u32 = 0x0000_2a0c;
const FIFO_ENG_CTXSW_TIMEOUT_DETECTION_ENABLED: u32 = 0x8000_0000;
/// `fifo_intr_0_err_mask` (bind, sched, chsw, memop timeout, lb) | pbdma_intr | ctxsw_timeout.
const FIFO_INTR_0_EN_MASK: u32 =
    0x1 | 0x100 | 0x1_0000 | 0x80_0000 | 0x100_0000 | 0x2000_0000 | 0x2;
/// `fifo_intr_0_channel_intr_pending_f`.
const FIFO_INTR_0_CHANNEL_INTR: u32 = 0x8000_0000;
/// `CTXSW_TIMEOUT_PERIOD_MS` (100) in microseconds, scaled by `nvgpu_ptimer_scale`: the
/// T194 PTIMER source runs at `PTIMER_REF_FREQ_HZ` (31.25 MHz), so the scale is 1.
const CTXSW_TIMEOUT_US: u32 = 100 * 1000;

/// `MC_RESET_CE_DELAY_US`: the wait before enabling an LCE.
const MC_RESET_CE_DELAY_US: u32 = 500;
/// `top_device_info_r(i)` = `0x22700 + 4 i`, 64 entries (`hw_top_gv11b.h`).
const TOP_DEVICE_INFO: u32 = 0x0002_2700;
const TOP_DEVICE_INFO_ENTRIES: u32 = 64;
/// `top_device_info_type_enum_lce_v`.
const TOP_DEVICE_INFO_TYPE_LCE: u32 = 0x13;
/// `top_num_ces_r`, value 4:0.
const TOP_NUM_CES: u32 = 0x0002_2444;
/// `ce_lce_opt_r(i)` = `0x104414 + 128 i`; `ce_lce_opt_force_barriers_npl__prod_f`.
const CE_LCE_OPT: u32 = 0x0010_4414;
const CE_LCE_STRIDE: u32 = 128;
const CE_LCE_OPT_FORCE_BARRIERS_NPL_PROD: u32 = 0x8;

/// Maximum LCE instances `lce_devices` reports (`top_device_info_data_inst_id_v` is 4 bits;
/// T194 has 3).
pub const MAX_LCE: usize = 4;

/// One LCE from `top_device_info`: its `NV_PMC_ENABLE` reset bit, runlist and host engine id
/// (the index of its `fifo_engine_status_r`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LceDevice {
    pub reset_bit: Option<u8>,
    pub runlist: Option<u8>,
    pub engine: Option<u8>,
}

/// The LCEs of `nvgpu_device_init` / `gv11b_top_parse_next_dev` over `top_device_info`, indexed
/// by instance. Each chain (bit 31 links the next word) carries an enum entry (type 2:
/// `runlist_enum` 24:21 valid with bit 4, `reset_enum` 13:9 valid with bit 2), an engine-type
/// entry (type 3: `type_enum` 30:2) and a data entry (type 1: `inst_id` 29:26).
pub fn lce_devices<I: Io>(io: &mut I) -> Result<[LceDevice; MAX_LCE], NvStatus> {
    let mut out = [LceDevice::default(); MAX_LCE];
    let mut dev = LceDevice::default();
    let (mut engine_type, mut inst) = (None, 0usize);
    for i in 0..TOP_DEVICE_INFO_ENTRIES {
        let word = read(io, TOP_DEVICE_INFO + 4 * i)?;
        match word & 0x3 {
            1 => inst = ((word >> 26) & 0xf) as usize,
            2 => {
                if word & 0x10 != 0 {
                    dev.runlist = Some(((word >> 21) & 0xf) as u8);
                }
                if word & 0x4 != 0 {
                    dev.reset_bit = Some(((word >> 9) & 0x1f) as u8);
                }
                if word & 0x20 != 0 {
                    dev.engine = Some(((word >> 26) & 0xf) as u8);
                }
            }
            3 => engine_type = Some((word >> 2) & 0x1fff_ffff),
            _ => {}
        }
        if word >> 31 == 0 {
            if engine_type == Some(TOP_DEVICE_INFO_TYPE_LCE) {
                if let Some(slot) = out.get_mut(inst) {
                    *slot = dev;
                }
            }
            (dev, engine_type, inst) = (LceDevice::default(), None, 0);
        }
    }
    Ok(out)
}

/// `fifo_engine_status_r(i)` = `0x2640 + 8 i` (`hw_fifo_gv11b.h`).
const FIFO_ENGINE_STATUS: u32 = 0x0000_2640;
/// `ce_lce_engctl_r(i)` = `0x10441c + 128 i`; `ce_lce_engctl_stallreq_true_f`.
const CE_LCE_ENGCTL: u32 = 0x0010_441c;
const CE_LCE_ENGCTL_STALLREQ: u32 = 0x100;

/// Whether the engine whose `fifo_engine_status_r` reads `engine_status` still holds `tsg`, as
/// `gv11b_fifo_check_eng_intr_pending` decides it without a pending engine interrupt: a
/// valid or saving context matches `ctx_id`, a loading one `next_id`, a switching one either;
/// an engine with no context (`ctx_status` invalid) does not hold it.
pub const fn engine_holds_tsg(engine_status: u32, tsg: u32) -> bool {
    let id = engine_status & 0xfff;
    let next_id = (engine_status >> 16) & 0xfff;
    match (engine_status >> 13) & 0x7 {
        1 | 6 => id == tsg,
        5 => next_id == tsg,
        7 => id == tsg || next_id == tsg,
        _ => false,
    }
}

/// The copy-engine half of nvgpu's preempt-timeout recovery (`nvgpu_engine_reset` for each
/// engine `gv11b_fifo_is_preempt_pending` left in `reset_eng_bitmask`): every LCE on `runlist`
/// that still holds `tsg` is halted (`gv11b_ce_halt_engine`: `ENGCTL` stall request) and put
/// through reset (`nvgpu_mc_reset_dev`: `mc_enable` off, then on after `MC_RESET_DELAY_US`).
/// Returns the `mc_enable` bits it reset.
pub fn reset_lces_holding_tsg<I: Io>(io: &mut I, runlist: u32, tsg: u32) -> Result<u32, NvStatus> {
    let mut reset = 0;
    for (inst, dev) in lce_devices(io)?.iter().enumerate() {
        let (Some(rl), Some(engine), Some(bit)) = (dev.runlist, dev.engine, dev.reset_bit) else {
            continue;
        };
        if u32::from(rl) != runlist
            || !engine_holds_tsg(read(io, FIFO_ENGINE_STATUS + 8 * u32::from(engine))?, tsg)
        {
            continue;
        }
        rmw(
            io,
            CE_LCE_ENGCTL + CE_LCE_STRIDE * inst as u32,
            CE_LCE_ENGCTL_STALLREQ,
            CE_LCE_ENGCTL_STALLREQ,
        )?;
        mc_enable(io, 1 << bit, false)?;
        io.delay_us(MC_RESET_DELAY_US);
        mc_enable(io, 1 << bit, true)?;
        reset |= 1 << bit;
    }
    Ok(reset)
}

/// `fifo_intr_0_ctxsw_timeout_pending_f`: the level summary of `fifo_intr_ctxsw_timeout_r`.
pub const FIFO_INTR_0_CTXSW_TIMEOUT: u32 = 0x2;
/// `fifo_intr_ctxsw_timeout_info_r(i)` = `0x3200 + 4 i`, `__size_1` 4.
const FIFO_INTR_CTXSW_TIMEOUT_INFO: u32 = 0x0000_3200;
const CTXSW_TIMEOUT_INFO_COUNT: u32 = 4;

/// What `service_ctxsw_timeout` found: the engines whose ctxsw timeout was pending, per engine
/// (index = host engine id, the first `CTXSW_TIMEOUT_INFO_COUNT`) its info word, and the
/// pending engines whose info word could not be read (their `info` slot stays 0).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CtxswTimeout {
    pub engines: u32,
    pub info: [u32; CTXSW_TIMEOUT_INFO_COUNT as usize],
    pub unreadable: u32,
}

/// The register half of `gv11b_fifo_handle_ctxsw_timeout`: read the pending engines, snap each
/// engine's info word (it only stays frozen while that engine's bit is pending), then clear
/// exactly the engines read. Until this write `fifo_intr_0` bit 1 stays asserted whatever is
/// written to `fifo_intr_0`, and every later timeout on the engine is reported only as
/// `DROPPED_TIMEOUT`. An engine whose info word reads as a PRI error is still cleared, so one
/// unreadable engine cannot keep the FIFO interrupt pending; it is reported in `unreadable`.
/// Only a failed read of the pending mask itself is an error (nothing is written then).
/// TSG recovery is the caller's: an info word names the TSG (`next_tsgid`
/// 29:16 for a load, `prev_tsgid` 13:0 for a save or switch, `ctxsw_state` 15:14) and whether
/// it still needs one (`status` 31:30 `AWAITING_ACK` or `ENG_WAS_RESET`).
pub fn service_ctxsw_timeout<I: Io>(io: &mut I) -> Result<CtxswTimeout, NvStatus> {
    let mut out = CtxswTimeout {
        engines: read(io, FIFO_INTR_CTXSW_TIMEOUT)?,
        ..CtxswTimeout::default()
    };
    if out.engines == 0 {
        return Ok(out);
    }
    for (i, slot) in out.info.iter_mut().enumerate() {
        if out.engines & (1 << i) != 0 {
            match read(io, FIFO_INTR_CTXSW_TIMEOUT_INFO + 4 * i as u32) {
                Ok(info) => *slot = info,
                Err(_) => out.unreadable |= 1 << i,
            }
        }
    }
    io.write32(FIFO_INTR_CTXSW_TIMEOUT, out.engines);
    Ok(out)
}

/// `gm20b_mc_get_devtype_reset_mask(g, NVGPU_DEVTYPE_LCE)`.
fn lce_reset_mask<I: Io>(io: &mut I) -> Result<u32, NvStatus> {
    Ok(lce_devices(io)?
        .iter()
        .filter_map(|d| d.reset_bit)
        .fold(0, |mask, bit| mask | 1 << bit))
}

/// `nvgpu_ce_init_support` for `GV11B` (no PCE2LCE remap): `nvgpu_mc_reset_devtype(LCE)` via
/// `gm20b_mc_enable_devtype` (20 us before disable, 500 us before enable), then
/// `gv11b_ce_init_prod_values`. The CE SLCG/BLCG/ELCG prod loads are not done (ungated).
pub fn ce_init_support<I: Io>(io: &mut I) -> NvStatus {
    status((|| {
        let mask = lce_reset_mask(io)?;
        io.delay_us(MC_RESET_DELAY_US);
        mc_enable(io, mask, false)?;
        io.delay_us(MC_RESET_CE_DELAY_US);
        mc_enable(io, mask, true)?;
        let num_lce = read(io, TOP_NUM_CES)? & 0x1f;
        for lce in 0..num_lce {
            rmw(
                io,
                CE_LCE_OPT + lce * CE_LCE_STRIDE,
                CE_LCE_OPT_FORCE_BARRIERS_NPL_PROD,
                CE_LCE_OPT_FORCE_BARRIERS_NPL_PROD,
            )?;
        }
        Ok(())
    })())
}

/// `gm20b_mc_enable`: read-modify-write `mc_enable`, read back, wait; a readback that differs
/// from the written value is an error (`-EINVAL` there).
fn mc_enable<I: Io>(io: &mut I, mask: u32, enable: bool) -> Result<(), NvStatus> {
    let v = read(io, MC_ENABLE)?;
    let want = if enable { v | mask } else { v & !mask };
    io.write32(MC_ENABLE, want);
    let back = read(io, MC_ENABLE)?;
    io.delay_us(MC_ENABLE_DELAY_US);
    if back != want {
        return Err(GENERIC);
    }
    Ok(())
}

/// `nvgpu_mc_reset_units(g, NVGPU_UNIT_FIFO)` -> `gm20b_mc_enable_units` off, then on after
/// `MC_RESET_DELAY_US`.
fn reset_pfifo<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    mc_enable(io, MC_ENABLE_PFIFO, false)?;
    io.delay_us(MC_RESET_DELAY_US);
    mc_enable(io, MC_ENABLE_PFIFO, true)
}

/// `gv11b_pbdma_setup_hw` on silicon: every PBDMA timeout period to its maximum.
fn pbdma_setup_hw<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    for i in 0..HOST_NUM_PBDMA {
        rmw(
            io,
            PBDMA_TIMEOUT_BASE + i * PBDMA_STRIDE,
            PBDMA_TIMEOUT_PERIOD_MAX,
            PBDMA_TIMEOUT_PERIOD_MAX,
        )?;
    }
    Ok(())
}

/// `enable_fifo_interrupts` without the CIC (MC-level) unit enable, which the platform
/// interrupt path owns: `gv11b_fifo_intr_0_enable(true)` (ctxsw timeout, PBDMA interrupts,
/// runlist and FIFO interrupt clear, enable mask) and `gk20a_fifo_intr_1_enable(true)`.
fn enable_interrupts<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    // `gv11b_fifo_ctxsw_timeout_enable(true)` on silicon.
    io.write32(FIFO_INTR_CTXSW_TIMEOUT, u32::MAX);
    io.write32(
        FIFO_ENG_CTXSW_TIMEOUT,
        CTXSW_TIMEOUT_US | FIFO_ENG_CTXSW_TIMEOUT_DETECTION_ENABLED,
    );
    // `gv11b_pbdma_intr_enable(true)`: `gm20b_pbdma_clear_all_intr`, then the stall masks.
    for i in 0..HOST_NUM_PBDMA {
        let off = i * PBDMA_STRIDE;
        io.write32(PBDMA_INTR_0 + off, u32::MAX);
        io.write32(PBDMA_INTR_1 + off, u32::MAX);
        let stall = read(io, PBDMA_INTR_STALL + off)?;
        io.write32(PBDMA_INTR_EN_0 + off, stall);
        let stall_1 = read(io, PBDMA_INTR_STALL_1 + off)?;
        io.write32(
            PBDMA_INTR_EN_1 + off,
            stall_1 & !PBDMA_INTR_STALL_1_HCE_ILLEGAL_OP,
        );
    }
    io.write32(FIFO_INTR_RUNLIST, u32::MAX);
    io.write32(FIFO_INTR_0, u32::MAX);
    io.write32(FIFO_INTR_EN_0, FIFO_INTR_0_EN_MASK);
    io.write32(FIFO_INTR_EN_1, FIFO_INTR_0_CHANNEL_INTR);
    Ok(())
}

/// `gv11b_init_fifo_reset_enable_hw` (silicon) + `gv11b_init_fifo_setup_hw`.
///
/// Not done here: the CE2/FIFO SLCG and FIFO BLCG prod tables (clock gating stays at its reset
/// value, ungated). `fifo_fb_timeout` is only changed on pre-silicon platforms.
pub fn reset_enable_hw<I: Io>(io: &mut I) -> NvStatus {
    status(
        reset_pfifo(io)
            .and_then(|()| pbdma_setup_hw(io))
            .and_then(|()| enable_interrupts(io))
            .and_then(|()| {
                rmw(
                    io,
                    FIFO_USERD_WRITEBACK,
                    FIFO_USERD_WRITEBACK_TIMER_MASK,
                    FIFO_USERD_WRITEBACK_TIMER_100US,
                )
            }),
    )
}

#[cfg(test)]
#[path = "gv11b_fifo_tests.rs"]
mod tests;
