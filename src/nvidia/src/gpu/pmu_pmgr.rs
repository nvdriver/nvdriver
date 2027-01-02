//! GV100 PMU `RM_PMU_UNIT_PMGR` (`0x18`) power monitor & hardware PMU idle-counter telemetry.
//!
//! All unit IDs, RPC function IDs, super-surface offsets, and register offsets are recovered
//! verbatim from proprietary 580.178.04 `nv-kernel.o_binary`:
//! - `RM_PMU_UNIT_PMGR = 0x18`:
//!   - `BOARDOBJ_GRP_CMD` (`func = 0`, `_nv012207rm` `0x6ab1490`)
//!   - `PMGR_LOAD` (`func = 2`, `_nv051627rm` `0x6abe2a0`, `rpc_size = 0x14`)
//!   - `PWR_MONITOR_GET_STATUS` (`func = 8`, `_nv051622rm` `0x6abe7e0`, `rpc_size = 0x294`)
//!   - Super-surface `CMD_SET` regions (GV100 `0x20_7a00`):
//!     - `PWR_DEVICE` (`classId = 0x28`, `_nv051697rm` `0x6ac4a60`): `off=0x0203b0, hdr=0x30, entry=0x150, fb=0x3240`
//!     - `PWR_CHANNEL` (`classId = 0x29`, `_nv053485rm` `0x6acb430`): `off=0x01bcf0, hdr=0xa0, entry=0x1e0, fb=0x46c0`
//!     - `PWR_EQUATION` (`classId = 0x26`, `_nv053467rm` `0x6ac44d0`): `off=0x01b0d0, hdr=0x10, entry=0x30, fb=0x0610`
//!     - `PWR_POLICY` (`classId = 0x27`, `_nv053437rm` `0x6ac3260`): `off=0x0132b0, hdr=0x20, entry=0x3f0, fb=0x7e20`
//! - Hardware GPU & Memory utilization counters (`_nv050960rm` `0x6a5c670`, `_nv050374rm` `0x6a5c190`):
//!   - `NV_PPWR_PMU_IDLE_MASK(i)  = 0x10a504 + i * 0x10`
//!   - `NV_PPWR_PMU_IDLE_COUNT(i) = 0x10a508 + i * 0x10` (read `& 0x7fff_ffff`, write `0x8000_0000` to reset)
//!   - `NV_PPWR_PMU_IDLE_CTRL(i)  = 0x10a50c + i * 0x10` (`1` = busy, `3` = always)
use super::bar0_poll::is_pri_fault_word;
use crate::gpu::registers::RegisterIo;

/// `RM_PMU_UNIT_PMGR` (`0x18`).
pub const UNIT_PMGR: u8 = 0x18;
/// `RM_PMU_RPC_ID_PMGR_BOARD_OBJ_GRP_CMD`.
pub const FUNC_BOARDOBJ_GRP_CMD: u8 = 0x00;
/// `RM_PMU_RPC_ID_PMGR_LOAD` (`_nv051627rm` `0x6abe2a0`).
pub const FUNC_PMGR_LOAD: u8 = 0x02;
/// `RM_PMU_RPC_ID_PMGR_PWR_MONITOR_GET_STATUS` (`_nv051622rm` `0x6abe7e0`).
pub const FUNC_PWR_MONITOR_GET_STATUS: u8 = 0x08;

/// BOARDOBJGRP class IDs for `RM_PMU_UNIT_PMGR`.
pub const CLASS_PWR_EQUATION: u8 = 0x26;
pub const CLASS_PWR_POLICY: u8 = 0x27;
pub const CLASS_PWR_DEVICE: u8 = 0x28;
pub const CLASS_PWR_CHANNEL: u8 = 0x29;

/// GV100 super-surface offsets & sizes for `PMGR` BOARDOBJGRPs (`CMD_SET`).
pub const SS_OFF_PWR_DEVICE_SET: u32 = 0x0002_03b0;
pub const SS_SIZE_PWR_DEVICE_SET: u32 = 0x3240;
pub const PWR_DEVICE_HDR_BYTES: usize = 0x30;
pub const PWR_DEVICE_ENTRY_BYTES: usize = 0x150;

pub const SS_OFF_PWR_CHANNEL_SET: u32 = 0x0001_bcf0;
pub const SS_SIZE_PWR_CHANNEL_SET: u32 = 0x46c0;
pub const PWR_CHANNEL_HDR_BYTES: usize = 0xa0;
pub const PWR_CHANNEL_ENTRY_BYTES: usize = 0x1e0;

/// Exact RPC buffer sizes (`_nv051627rm` = `0x14`, `_nv051622rm` = `0x294`).
pub const RPC_SIZE_BOARDOBJGRP_CMD: usize = 0x14;
pub const RPC_SIZE_PMGR_LOAD: usize = 0x14;
pub const RPC_SIZE_PWR_MONITOR_GET_STATUS: usize = 0x294;
pub const PWR_MONITOR_MAX_CHANNELS: usize = 32;
pub const PWR_CHANNEL_STATUS_BYTES: usize = 20;

/// Hardware PMU idle counter registers (`_nv050960rm` `0x6a5c670`, `_nv050374rm` `0x6a5c190`).
pub const PMU_IDLE_STATUS: u32 = 0x0010_a500;
pub const PMU_IDLE_MASK_BASE: u32 = 0x0010_a504;
pub const PMU_IDLE_COUNT_BASE: u32 = 0x0010_a508;
pub const PMU_IDLE_CTRL_BASE: u32 = 0x0010_a50c;
pub const PMU_IDLE_STRIDE: u32 = 0x10;
pub const PMU_IDLE_COUNT_RESET: u32 = 0x8000_0000;
pub const PMU_IDLE_COUNT_MASK: u32 = 0x7fff_ffff;
pub const PMU_IDLE_CTRL_IDLE: u32 = 0x0000_0001;
pub const PMU_IDLE_CTRL_BUSY: u32 = 0x0000_0002;
pub const PMU_IDLE_CTRL_ALWAYS: u32 = 0x0000_0003;

/// Second and third mask word of an idle counter: `0x10aa34 + 8 * i` and `0x10a840 + 4 * i`.
pub const PMU_IDLE_MASK_1_BASE: u32 = 0x0010_aa34;
pub const PMU_IDLE_MASK_1_STRIDE: u32 = 8;
pub const PMU_IDLE_MASK_2_BASE: u32 = 0x0010_a840;
pub const PMU_IDLE_MASK_2_STRIDE: u32 = 4;

/// Stock's GV100 mask for the compute counter: GR (bit 0) and the copy engines. Three functions
/// write one word each (`_nv050376rm`, `_nv050377rm`, `_nv050379rm`; `Perf` HAL slot `0x158`), and
/// a V100 trace of stock has the same three words. envytools (GT215 names) calls bits 19..21 of
/// the first word PCOPY0..2; that they mean the same on GV100, and that the other two words are
/// PCOPY3..8, is an inference from the count of nine engines.
pub const IDLE_MASK_GR: u32 = 0x0038_0001;
pub const IDLE_MASK_1_GR: u32 = 0x0070_0000;
pub const IDLE_MASK_2_GR: u32 = 0x0000_0007;
/// Bit 7 is FB / LTC memory busy, and stock's GV100 memory counter has nothing else. Bit 29 (PCIe)
/// must stay out: this counter has to read zero before an HBM PLL write, and the driver's own
/// register accesses are PCIe traffic (about 500,000 counts a second on an idle V100).
pub const IDLE_MASK_FB: u32 = 0x80;

/// Idle counter and mask of NVDEC, NVENC0, NVENC1 and NVENC2. The masks and the NVENC counters are
/// stock's for GV100 (`_nv050376rm`, `_nv050454rm`; which engine has which: `_nv050822rm`), and a
/// V100 trace of stock has the same. Stock has NVDEC on counter 0, which is the total here, so it is
/// on 3. Counter 4 is not used: stock has the FB alone on it.
pub const VIDEO_IDLE: [(u32, u32); 4] = [(3, 0x20), (6, 0x2_0000), (5, 0x40_0000), (7, 0x8000)];
/// Time between two samples of the idle counters, in microseconds.
pub const IDLE_SAMPLE_PERIOD_US: u32 = 1_000_000;

/// Maxwell `PMU_IDLE_MASK` bits from 580.178.04 `_nv050374rm` (`0x8ec980`) and
/// `_nv050368rm` (`0x8ed2e0`): Maxwell does not use GV100's `MASK_1`/`MASK_2` registers.
/// Graphics (bit 0) plus CE0 (bit 19) and CE2 (bit 21).
pub const IDLE_MASK_MAXWELL_GR: u32 = 0x0028_0001;
/// Memory controller / LTC busy (bit 7).
pub const IDLE_MASK_MAXWELL_FB: u32 = 0x0000_0080;
/// NVDEC busy (bit 5).
pub const IDLE_MASK_MAXWELL_NVDEC: u32 = 0x0000_0020;
/// NVENC0 busy (bit 17).
pub const IDLE_MASK_MAXWELL_NVENC0: u32 = 0x0002_0000;

/// Saved `(IDLE_MASK, IDLE_CTRL)` state for Maxwell PMU idle counters `0..5`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedMaxwellIdleCounters {
    entries: [(u32, u32); 5],
    reset_pending: bool,
}

impl SavedMaxwellIdleCounters {
    /// Returns a zeroed placeholder for static recovery tables.
    pub const fn zeroed() -> Self {
        Self {
            entries: [(0, 0); 5],
            reset_pending: false,
        }
    }

    /// Constructs a saved baseline from captured `(IDLE_MASK, IDLE_CTRL)` register pairs.
    pub const fn from_entries(entries: [(u32, u32); 5]) -> Self {
        Self {
            entries,
            reset_pending: false,
        }
    }

    /// Returns the captured `(IDLE_MASK, IDLE_CTRL)` register pairs for counters `0..5`.
    pub const fn entries(&self) -> [(u32, u32); 5] {
        self.entries
    }

    /// Returns `true` when the previous counter reset failed and the next window must be retried.
    pub const fn reset_pending(&self) -> bool {
        self.reset_pending
    }

    /// Invalidates the active sampling window so the next poll resets counters and skips stale deltas
    /// while preserving the captured restore baseline.
    pub fn invalidate_window(&mut self) {
        self.reset_pending = true;
    }
}

/// Outcome of configuring Maxwell hardware PMU idle counters `0..5`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxwellIdleInit {
    /// All five counters were configured and reset cleanly.
    Active(SavedMaxwellIdleCounters),
    /// Configuration was refused before writes, or a write failed and rolled back cleanly.
    NotConfigured,
    /// A configuration write failed and at least one rollback write also failed;
    /// retain the saved baseline so park exit can retry restoration.
    RollbackFailed(SavedMaxwellIdleCounters),
}

/// Outcome of sampling Maxwell hardware PMU idle counters `0..5`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxwellIdleSample {
    /// A completed counter window (`total >= 100`) produced fresh utilization values.
    /// The third field is the raw `total` reference counter window for clock-ratio FB scaling.
    Sample(HwIdleSample, VideoUtil, u32),
    /// Window is still accumulating (`total < 100`) or discarding a `reset_pending` retry;
    /// callers should keep the previously published utilization values.
    KeepPrevious,
    /// A register read failed or returned a fault word; hardware telemetry is unavailable.
    Unavailable,
}

/// Configures Maxwell hardware PMU idle counters `0..5` (total, GR+CE, FB, NVDEC, NVENC0).
///
/// Follows 580.178.04 `_nv050374rm` (`0x8ec980`) and `_nv050368rm` (`0x8ed2e0`): reads and
/// validates all five `(mask, ctrl)` pairs before any write, RMWs only the low 2 mode bits of
/// `IDLE_CTRL`, and never touches GV100's `PMU_IDLE_MASK_1_BASE` / `PMU_IDLE_MASK_2_BASE`.
/// Checks every configuration write and rolls back already-written `(mask, ctrl)` pairs on error,
/// returning `RollbackFailed(saved)` if any rollback write fails so callers can retry cleanup.
pub fn init_maxwell_hw_idle_counters<R: RegisterIo>(regs: &mut R) -> MaxwellIdleInit {
    let mut entries = [(0u32, 0u32); 5];
    for (i, slot) in entries.iter_mut().enumerate() {
        let off = (i as u32) * PMU_IDLE_STRIDE;
        let Ok(mask) = regs.read32(PMU_IDLE_MASK_BASE + off) else {
            return MaxwellIdleInit::NotConfigured;
        };
        let Ok(ctrl) = regs.read32(PMU_IDLE_CTRL_BASE + off) else {
            return MaxwellIdleInit::NotConfigured;
        };
        if is_pri_fault_word(mask) || is_pri_fault_word(ctrl) {
            return MaxwellIdleInit::NotConfigured;
        }
        *slot = (mask, ctrl);
    }
    const CONFIG: [(u32, u32); 5] = [
        (0, PMU_IDLE_CTRL_ALWAYS),
        (IDLE_MASK_MAXWELL_GR, PMU_IDLE_CTRL_BUSY),
        (IDLE_MASK_MAXWELL_FB, PMU_IDLE_CTRL_BUSY),
        (IDLE_MASK_MAXWELL_NVDEC, PMU_IDLE_CTRL_BUSY),
        (IDLE_MASK_MAXWELL_NVENC0, PMU_IDLE_CTRL_BUSY),
    ];
    let mut init_reset_ok = true;
    for (i, &(mask, mode)) in CONFIG.iter().enumerate() {
        let off = (i as u32) * PMU_IDLE_STRIDE;
        let next_ctrl = (entries[i].1 & !3) | mode;
        let mut ctrl_written = false;
        let ok = if write_and_verify_reg(regs, PMU_IDLE_MASK_BASE + off, mask) {
            ctrl_written = true;
            if write_and_verify_reg(regs, PMU_IDLE_CTRL_BASE + off, next_ctrl) {
                let count_addr = PMU_IDLE_COUNT_BASE + off;
                let prev = read_valid_idle_count(regs, count_addr);
                if prev.is_none() {
                    init_reset_ok = false;
                }
                let reset_written = regs.write32(count_addr, PMU_IDLE_COUNT_RESET).is_ok();
                if reset_written {
                    if !confirm_idle_counter_reset(regs, count_addr, prev) {
                        init_reset_ok = false;
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if !ok {
            let mut rollback_ok = true;
            if ctrl_written && !write_and_verify_reg(regs, PMU_IDLE_CTRL_BASE + off, entries[i].1) {
                rollback_ok = false;
            }
            if !write_and_verify_reg(regs, PMU_IDLE_MASK_BASE + off, entries[i].0) {
                rollback_ok = false;
            }
            for j in (0..i).rev() {
                let prev_off = (j as u32) * PMU_IDLE_STRIDE;
                if !write_and_verify_reg(regs, PMU_IDLE_MASK_BASE + prev_off, entries[j].0) {
                    rollback_ok = false;
                }
                if !write_and_verify_reg(regs, PMU_IDLE_CTRL_BASE + prev_off, entries[j].1) {
                    rollback_ok = false;
                }
            }
            return if rollback_ok {
                MaxwellIdleInit::NotConfigured
            } else {
                MaxwellIdleInit::RollbackFailed(SavedMaxwellIdleCounters {
                    entries,
                    reset_pending: false,
                })
            };
        }
    }
    MaxwellIdleInit::Active(SavedMaxwellIdleCounters {
        entries,
        reset_pending: !init_reset_ok,
    })
}

fn write_and_verify_reg<R: RegisterIo>(regs: &mut R, addr: u32, value: u32) -> bool {
    regs.write32(addr, value).is_ok() && regs.read32(addr) == Ok(value)
}

fn read_valid_idle_count<R: RegisterIo>(regs: &mut R, addr: u32) -> Option<u32> {
    regs.read32(addr)
        .ok()
        .filter(|&v| !is_pri_fault_word(v))
        .map(|v| v & PMU_IDLE_COUNT_MASK)
}

fn confirm_idle_counter_reset<R: RegisterIo>(regs: &mut R, addr: u32, prev: Option<u32>) -> bool {
    let Some(after) = read_valid_idle_count(regs, addr) else {
        return false;
    };
    !matches!(prev, Some(p) if p > 0 && after >= p)
}

fn reset_maxwell_hw_idle_counts<R: RegisterIo>(
    regs: &mut R,
    prev_counts: Option<&[u32; 5]>,
) -> bool {
    let mut all_ok = true;
    for i in 0..5usize {
        let addr = PMU_IDLE_COUNT_BASE + (i as u32) * PMU_IDLE_STRIDE;
        let prev = match prev_counts {
            Some(counts) => Some(counts[i]),
            None => {
                let p = read_valid_idle_count(regs, addr);
                if p.is_none() {
                    all_ok = false;
                }
                p
            }
        };
        if regs.write32(addr, PMU_IDLE_COUNT_RESET).is_err() {
            all_ok = false;
            continue;
        }
        if !confirm_idle_counter_reset(regs, addr, prev) {
            all_ok = false;
        }
    }
    all_ok
}

fn maxwell_idle_pct(busy: u32, total: u32) -> u32 {
    ((u64::from(busy) * 100) / u64::from(total)).min(100) as u32
}

/// Scales Maxwell raw FB idle counter counts to NVML memory utilization percent.
///
/// Matches stock 580.178.04 `nv-kernel.o_binary`:
/// - `_nv020198rm` (`0x187fb0`, `clkDomainApiNumToHalNum`): `0x10` (`MCLK`) -> `0x05`,
///   `0x1000` (`GPC2CLK`) -> `0x0d`, `0x2000` (`LTC2CLK`) -> `0x15`,
///   `0x4000` (`XBAR2CLK`) -> `0x0e`, `0x0002` (`XBARCLK`) -> `0x02`.
/// - `_nv050822rm` (`0x8ec540`) / `_nv050823rm` (`0x8f0f90`): FB slot (`flags = 0x4`,
///   `clk_domain = 0x10` MCLK) uses `base_divisor = 0x28` (40) on 2x-clock Maxwell (`pClk+0x7ef == 0`).
/// - `_nv049903rm` (`0x8ef1f0`): divisor = `40 * MCLK` (`clkWhich = 0x05`); multiplier =
///   `100 * XBAR2CLK` (`clkWhich = 0x0e`, i.e. `2 * xbar_khz`, or `LTC2CLK` `0x15` on chips with
///   `pPerf+0x1b6c & 0x2000 != 0`).
/// - `_nv050960rm` (`0x8ece60`) / `_nv051004rm` (`0x8ef390`):
///   stock computes `min(100, ((raw_fb * multiplier) / divisor) / (total / 100))`.
///   Matching [`sample_maxwell_hw_idle_counters`] below, we intentionally combine the
///   division in widened `u64` as `min(100, (raw_fb * 500 * xbar_khz) / (total * mclk_khz))`
///   instead of truncating `total / 100` first (stock divergence SD-3043), so small valid windows
///   (`100 <= total < 1000`, e.g. `total = 150`) do not skew upward (40% exact vs 61% skewed).
///
/// `bus_khz` is the 1x reference clock corresponding to `_nv049903rm`'s multiplier domain:
/// `XBAR2CLK` (`clkWhich = 0x0e`) by default, or `LTC2CLK` (`clkWhich = 0x15`) on chips with
/// `pPerf+0x1b6c & 0x2000 != 0`. Callers are responsible for passing the chip's selected domain.
///
/// Falls back to unscaled `maxwell_idle_pct(raw_fb_busy, total)` when either live clock
/// is unavailable (`0`), matching `_nv049903rm`'s skip behavior. Uses pure `u64` math so
/// `no_std` kernel builds never emit `__udivti3`.
pub fn scale_maxwell_fb_util(raw_fb_busy: u32, total: u32, bus_khz: u32, mclk_khz: u32) -> u32 {
    if total == 0 {
        return 0;
    }
    if bus_khz == 0 || mclk_khz == 0 {
        return maxwell_idle_pct(raw_fb_busy, total);
    }
    // stock divergence SD-3043: combined u64 division avoids small-window total/100 truncation skew.
    let num = u64::from(raw_fb_busy)
        .checked_mul(500)
        .and_then(|v| v.checked_mul(u64::from(bus_khz)));
    let den = u64::from(total).checked_mul(u64::from(mclk_khz));
    if let (Some(n), Some(d)) = (num, den) {
        (n / d).min(100) as u32
    } else {
        let scaled_busy = u64::from(raw_fb_busy)
            .saturating_mul(5)
            .saturating_mul(u64::from(bus_khz))
            / u64::from(mclk_khz);
        ((scaled_busy.min(u64::from(total)) * 100) / u64::from(total)).min(100) as u32
    }
}

/// Samples Maxwell hardware PMU idle counters `0..5` and resets them for the next window.
///
/// Matches 580.178.04 `_nv050960rm` (`0x8ece60`) counter layout, using widened `u64` scaling
/// `(busy * 100) / total` so small valid windows (`100 <= total < 1000`) do not skew upward
/// from truncating `total / 100`. Returns `Unavailable` on read/fault errors and
/// `KeepPrevious` while accumulating (`total < 100`) or retrying a failed counter reset.
/// Stock divergence SD-3043.
pub fn sample_maxwell_hw_idle_counters<R: RegisterIo>(
    regs: &mut R,
    saved: &mut SavedMaxwellIdleCounters,
) -> MaxwellIdleSample {
    if saved.reset_pending {
        saved.reset_pending = !reset_maxwell_hw_idle_counts(regs, None);
        return MaxwellIdleSample::KeepPrevious;
    }
    let mut raw = [0u32; 5];
    for (i, slot) in raw.iter_mut().enumerate() {
        let Ok(val) = regs.read32(PMU_IDLE_COUNT_BASE + (i as u32) * PMU_IDLE_STRIDE) else {
            return MaxwellIdleSample::Unavailable;
        };
        if is_pri_fault_word(val) {
            return MaxwellIdleSample::Unavailable;
        }
        *slot = val;
    }
    let total = raw[0] & PMU_IDLE_COUNT_MASK;
    if total < 100 {
        return MaxwellIdleSample::KeepPrevious;
    }
    let raw_gr_busy = raw[1] & PMU_IDLE_COUNT_MASK;
    let raw_fb_busy = raw[2] & PMU_IDLE_COUNT_MASK;
    let raw_dec = raw[3] & PMU_IDLE_COUNT_MASK;
    let raw_enc = raw[4] & PMU_IDLE_COUNT_MASK;
    let prev_counts = [total, raw_gr_busy, raw_fb_busy, raw_dec, raw_enc];
    if !reset_maxwell_hw_idle_counts(regs, Some(&prev_counts)) {
        saved.reset_pending = true;
    }
    // stock divergence SD-3043: widened u64 percentage calculation avoids small-window total/100 truncation skew for GPU, FB, NVDEC, and NVENC.
    MaxwellIdleSample::Sample(
        HwIdleSample {
            gpu_pct: maxwell_idle_pct(raw_gr_busy, total),
            mem_pct: maxwell_idle_pct(raw_fb_busy, total),
            raw_gr_busy,
            raw_fb_busy,
        },
        VideoUtil {
            encoder: Some(maxwell_idle_pct(raw_enc, total)),
            decoder: Some(maxwell_idle_pct(raw_dec, total)),
        },
        total,
    )
}

/// Restores the `(IDLE_MASK, IDLE_CTRL)` pairs captured by [`init_maxwell_hw_idle_counters`].
///
/// Attempts every restoration write even if an earlier write fails, then reads each register back
/// so silently dropped writes (e.g. during a transient AER recovery window) cannot clear the
/// retained baseline. Returns `true` only when all ten writes and readbacks match.
#[must_use]
pub fn restore_maxwell_hw_idle_counters<R: RegisterIo>(
    regs: &mut R,
    saved: &SavedMaxwellIdleCounters,
) -> bool {
    let mut all_ok = true;
    for (i, &(mask, ctrl)) in saved.entries.iter().enumerate() {
        let off = (i as u32) * PMU_IDLE_STRIDE;
        if !write_and_verify_reg(regs, PMU_IDLE_MASK_BASE + off, mask) {
            all_ok = false;
        }
        if !write_and_verify_reg(regs, PMU_IDLE_CTRL_BASE + off, ctrl) {
            all_ok = false;
        }
    }
    all_ok
}

/// Parsed summary of a single VBIOS `BIT 'P'` `P[10]` Power Device entry (v2.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosPwrDevice {
    pub index: u8,
    pub dev_type: u8,
    pub i2c_dev_idx: u8,
    pub param0: u32,
}

/// Parsed summary of a single VBIOS `BIT 'P'` `P[15]` Power Channel entry (v2.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosPwrChannel {
    pub index: u8,
    pub chan_type: u8,
    pub pwr_rail: u8,
    pub pwr_dev_idx: u8,
}

/// Decoded `PWR_MONITOR_GET_STATUS` channel reading (`20` bytes per channel in `_nv051622rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PwrChannelReading {
    pub pwr_avg_mw: u32,
    pub volt_avg_uv: u32,
    pub curr_avg_ma: u32,
}

/// Parses active `PWR_DEVICE` entries from a VBIOS `BIT 'P'` `P[10]` table (v2.0).
pub fn parse_vbios_pwr_devices(table: &[u8], out: &mut [VbiosPwrDevice; 8]) -> usize {
    if table.len() < 4 || table[0] < 0x20 {
        return 0;
    }
    let hsz = usize::from(table[1]);
    let esz = usize::from(table[2]);
    let ecnt = usize::from(table[3]);
    if esz < 8 || hsz > table.len() {
        return 0;
    }
    let mut n = 0usize;
    for idx in 0..ecnt.min(32) {
        let Some(off) = idx.checked_mul(esz).and_then(|d| hsz.checked_add(d)) else {
            break;
        };
        let Some(end) = off.checked_add(esz) else {
            break;
        };
        let Some(e) = table.get(off..end) else {
            break;
        };
        let dev_type = e[0];
        if dev_type == 0 || dev_type == 0xff {
            continue;
        }
        if n < out.len() {
            let param0 = crate::le::idx::u32(e, 2);
            out[n] = VbiosPwrDevice {
                index: idx as u8,
                dev_type,
                i2c_dev_idx: e[1],
                param0,
            };
            n += 1;
        }
    }
    n
}

/// Parses active `PWR_CHANNEL` entries from a VBIOS `BIT 'P'` `P[15]` table (v2.0).
pub fn parse_vbios_pwr_channels(table: &[u8], out: &mut [VbiosPwrChannel; 16]) -> usize {
    if table.len() < 4 || table[0] < 0x20 {
        return 0;
    }
    let hsz = usize::from(table[1]);
    let esz = usize::from(table[2]);
    let ecnt = usize::from(table[3]);
    if esz < 16 || hsz > table.len() {
        return 0;
    }
    let mut n = 0usize;
    for idx in 0..ecnt.min(32) {
        let Some(off) = idx.checked_mul(esz).and_then(|d| hsz.checked_add(d)) else {
            break;
        };
        let Some(end) = off.checked_add(esz) else {
            break;
        };
        let Some(e) = table.get(off..end) else {
            break;
        };
        let chan_type = e[0];
        if chan_type == 0 || chan_type == 0xff {
            continue;
        }
        if n < out.len() {
            out[n] = VbiosPwrChannel {
                index: idx as u8,
                chan_type,
                pwr_rail: e[1],
                pwr_dev_idx: e[14],
            };
            n += 1;
        }
    }
    n
}

/// Built-in headless idle P-state governor (`#169`, `nvidia-pstated` in-kernel).
///
/// Tracks consecutive idle 1 Hz ticks (`gpu_util_pct == 0`) and transitions `Active -> LowPower`
/// after `delay_secs`, waking back to `Active` immediately on any activity (`gpu_util_pct > 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdlePstateMode {
    Active,
    LowPower,
}

/// Default GV100 low-power idle GPC NAFLL NDIV (`74 * 7.5 MHz = 555 MHz`, boot clock).
pub const IDLE_PSTATE_DEFAULT_NDIV: u16 = crate::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV;
/// Safe lower/upper bounds for `idle_pstate_gpc_khz` -> GV100 GPC NAFLL NDIV (`555..=1290 MHz`),
/// aligned with `gv100_p0_boost::MIN_SAFE_GPC_NDIV` so every clamped idle NDIV is accepted.
pub const IDLE_PSTATE_MIN_NDIV: u16 = crate::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV;
pub const IDLE_PSTATE_MAX_NDIV: u16 = 172;

/// Converts `idle_pstate_gpc_khz` (`0` = safe architecture default) into a clamped
/// GV100 GPC NAFLL NDIV (`7.5 MHz` per NDIV step).
#[inline]
pub const fn idle_gpc_ndiv_for_khz(khz: u32) -> u16 {
    if khz == 0 {
        return IDLE_PSTATE_DEFAULT_NDIV;
    }
    let ndiv = khz.saturating_add(3_750) / 7_500;
    if ndiv < IDLE_PSTATE_MIN_NDIV as u32 {
        IDLE_PSTATE_MIN_NDIV
    } else if ndiv > IDLE_PSTATE_MAX_NDIV as u32 {
        IDLE_PSTATE_MAX_NDIV
    } else {
        ndiv as u16
    }
}

/// Converts `idle_pstate_gpc_khz` when dynamic PMU V/F is active: defaults to P8 `300 MHz`
/// (`DEFAULT_IDLE_P8_GPC_NDIV = 40`) and allows down to `135 MHz` (`MIN_IDLE_GPC_NDIV = 18`);
/// when V/F is inactive, preserves the boot-rail `555 MHz` (`74`) floor.
#[inline]
pub const fn idle_gpc_ndiv_for_khz_with_vf(khz: u32, vf_active: bool) -> u16 {
    if !vf_active {
        return idle_gpc_ndiv_for_khz(khz);
    }
    if khz == 0 {
        return crate::gpu::gv100_p0_boost::DEFAULT_IDLE_P8_GPC_NDIV;
    }
    let min_ndiv = crate::gpu::gv100_p0_boost::MIN_IDLE_GPC_NDIV;
    let ndiv = khz.saturating_add(3_750) / 7_500;
    if ndiv < min_ndiv as u32 {
        min_ndiv
    } else if ndiv > IDLE_PSTATE_MAX_NDIV as u32 {
        IDLE_PSTATE_MAX_NDIV
    } else {
        ndiv as u16
    }
}

/// Returns the safe LOGIC rail voltage (uV) for an idle target `target_ndiv`:
/// - When `target_ndiv <= MIN_SAFE_GPC_NDIV` (verified P8 low-power idle clocks where
///   `XBAR/NVD/SYS` are also stepped down to `555 MHz` via `set_gv100_idle_clocks`),
///   returns `IDLE_VOLT_UV` (`650 mV`, respecting `vbios_min_uv`).
/// - When an explicit `idle_pstate_gpc_khz` override exceeds `MIN_SAFE_GPC_NDIV`
///   (e.g. `1290 MHz` / NDIV `172` with P0 fabric clocks), returns the calibrated
///   V/F voltage for `target_ndiv` instead of dropping the rail to `650 mV`.
#[inline]
pub const fn idle_target_volt_uv(target_ndiv: u16, vbios_min_uv: u32, vbios_max_uv: u32) -> u32 {
    if target_ndiv <= crate::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV {
        let lo = crate::gpu::pmu_volt::clamp_safe_volt_uv(vbios_min_uv);
        let idle = crate::gpu::pmu_volt::IDLE_VOLT_UV;
        if idle < lo {
            lo
        } else {
            idle
        }
    } else {
        crate::gpu::pmu_volt::target_volt_uv_for_ndiv_bounded(
            target_ndiv,
            vbios_min_uv,
            vbios_max_uv,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdlePstateGovernor {
    mode: IdlePstateMode,
    idle_secs: u32,
    transitions: u64,
    total_idle_secs: u64,
    applied_idle_ndiv: Option<u16>,
}

impl IdlePstateGovernor {
    pub const fn new() -> Self {
        Self {
            mode: IdlePstateMode::Active,
            idle_secs: 0,
            transitions: 0,
            total_idle_secs: 0,
            applied_idle_ndiv: None,
        }
    }

    pub const fn mode(&self) -> IdlePstateMode {
        self.mode
    }

    pub const fn transitions(&self) -> u64 {
        self.transitions
    }

    pub const fn total_idle_secs(&self) -> u64 {
        self.total_idle_secs
    }

    pub const fn current_idle_secs(&self) -> u32 {
        self.idle_secs
    }

    pub const fn applied_idle_ndiv(&self) -> Option<u16> {
        self.applied_idle_ndiv
    }

    /// Advances the governor by one 1 Hz tick; returns `Some(new_mode)` on state transitions.
    pub fn tick(
        &mut self,
        enabled: bool,
        delay_secs: u32,
        gpu_util_pct: u32,
    ) -> Option<IdlePstateMode> {
        self.tick_with_activity(enabled, delay_secs, gpu_util_pct, false)
    }

    /// Advances the governor by one 1 Hz tick while also honoring immediate channel/RM
    /// `activity_seen` wake notifications so bursts of work restore P0 without waiting
    /// for a non-zero hardware utilization sample.
    pub fn tick_with_activity(
        &mut self,
        enabled: bool,
        delay_secs: u32,
        gpu_util_pct: u32,
        activity_seen: bool,
    ) -> Option<IdlePstateMode> {
        self.tick_with_clock(
            enabled,
            delay_secs,
            gpu_util_pct,
            activity_seen,
            IDLE_PSTATE_DEFAULT_NDIV,
            IDLE_PSTATE_DEFAULT_NDIV,
            |_, _| true,
        )
    }

    /// Transactional 1 Hz tick: invokes `apply_clock(target_mode, target_ndiv)` before
    /// committing any `Active <-> LowPower` transition, and re-applies `idle_ndiv` live if
    /// `idle_pstate_gpc_khz` changes while already in `LowPower`.
    #[allow(clippy::too_many_arguments)]
    pub fn tick_with_clock<F: FnMut(IdlePstateMode, u16) -> bool>(
        &mut self,
        enabled: bool,
        delay_secs: u32,
        gpu_util_pct: u32,
        activity_seen: bool,
        idle_ndiv: u16,
        active_ndiv: u16,
        apply_clock: F,
    ) -> Option<IdlePstateMode> {
        self.tick_with_clock_paced(
            enabled,
            delay_secs,
            gpu_util_pct,
            activity_seen,
            idle_ndiv,
            active_ndiv,
            true,
            apply_clock,
        )
    }

    /// Variant of [`Self::tick_with_clock`] that separates immediate lock/wake reconciliation
    /// from 1 Hz elapsed-second accounting. When `advance_elapsed_sec` is `false` (e.g. an
    /// out-of-cadence clock-lock update on a 200 ms tick), wakes from `LowPower` and live
    /// `idle_ndiv` updates while already in `LowPower` apply immediately, but `idle_secs`
    /// and `total_idle_secs` do not advance and an `Active` GPU does not enter `LowPower` early.
    #[allow(clippy::too_many_arguments)]
    pub fn tick_with_clock_paced<F: FnMut(IdlePstateMode, u16) -> bool>(
        &mut self,
        enabled: bool,
        delay_secs: u32,
        gpu_util_pct: u32,
        activity_seen: bool,
        idle_ndiv: u16,
        active_ndiv: u16,
        advance_elapsed_sec: bool,
        mut apply_clock: F,
    ) -> Option<IdlePstateMode> {
        if !enabled || gpu_util_pct > 0 || activity_seen {
            self.idle_secs = 0;
            if self.mode != IdlePstateMode::Active {
                if !apply_clock(IdlePstateMode::Active, active_ndiv) {
                    return None;
                }
                self.mode = IdlePstateMode::Active;
                self.applied_idle_ndiv = None;
                self.transitions = self.transitions.saturating_add(1);
                return Some(IdlePstateMode::Active);
            }
            return None;
        }
        if self.mode == IdlePstateMode::LowPower {
            if advance_elapsed_sec {
                self.idle_secs = self.idle_secs.saturating_add(1);
                self.total_idle_secs = self.total_idle_secs.saturating_add(1);
            }
            if self.applied_idle_ndiv != Some(idle_ndiv) {
                if apply_clock(IdlePstateMode::LowPower, idle_ndiv) {
                    self.applied_idle_ndiv = Some(idle_ndiv);
                } else {
                    // A failed live reconfiguration may have partially mutated hardware
                    // (e.g. rail or fabric clocks before GPC readback failed); clear the
                    // cached NDIV so even reverting to the previous target reapplies.
                    self.applied_idle_ndiv = None;
                }
            }
            return None;
        }
        if !advance_elapsed_sec {
            return None;
        }
        let threshold = if delay_secs == 0 { 1 } else { delay_secs };
        self.idle_secs = self.idle_secs.saturating_add(1);
        if self.idle_secs >= threshold {
            if !apply_clock(IdlePstateMode::LowPower, idle_ndiv) {
                return None;
            }
            self.mode = IdlePstateMode::LowPower;
            self.applied_idle_ndiv = Some(idle_ndiv);
            self.transitions = self.transitions.saturating_add(1);
            self.total_idle_secs = self.total_idle_secs.saturating_add(1);
            return Some(IdlePstateMode::LowPower);
        }
        None
    }

    /// [`Self::tick_with_clock`] that also stores every NDIV `apply_clock` wrote
    /// successfully in `live_ndiv` (`SavedP0State::cur_gpc_ndiv`): entering `LowPower`,
    /// re-applying a changed `idle_ndiv` while already in `LowPower`, and waking to
    /// `Active`. A failed write leaves it unchanged. This keeps reports of the clock in
    /// effect, such as the capped-request notice, from naming the active clock while the
    /// GPU idles at the floor (#367). It never touches the GPC retune baseline.
    #[allow(clippy::too_many_arguments)]
    pub fn tick_tracking_live_ndiv<F: FnMut(IdlePstateMode, u16) -> bool>(
        &mut self,
        enabled: bool,
        delay_secs: u32,
        gpu_util_pct: u32,
        activity_seen: bool,
        idle_ndiv: u16,
        active_ndiv: u16,
        live_ndiv: Option<&mut u16>,
        apply_clock: F,
    ) -> Option<IdlePstateMode> {
        self.tick_tracking_live_ndiv_paced(
            enabled,
            delay_secs,
            gpu_util_pct,
            activity_seen,
            idle_ndiv,
            active_ndiv,
            true,
            live_ndiv,
            apply_clock,
        )
    }

    /// [`Self::tick_tracking_live_ndiv`] with explicit 1 Hz elapsed-second pacing
    /// (`advance_elapsed_sec`), delegating to [`Self::tick_with_clock_paced`].
    #[allow(clippy::too_many_arguments)]
    pub fn tick_tracking_live_ndiv_paced<F: FnMut(IdlePstateMode, u16) -> bool>(
        &mut self,
        enabled: bool,
        delay_secs: u32,
        gpu_util_pct: u32,
        activity_seen: bool,
        idle_ndiv: u16,
        active_ndiv: u16,
        advance_elapsed_sec: bool,
        live_ndiv: Option<&mut u16>,
        mut apply_clock: F,
    ) -> Option<IdlePstateMode> {
        let mut written = None;
        let transition = self.tick_with_clock_paced(
            enabled,
            delay_secs,
            gpu_util_pct,
            activity_seen,
            idle_ndiv,
            active_ndiv,
            advance_elapsed_sec,
            |mode, ndiv| {
                let ok = apply_clock(mode, ndiv);
                if ok {
                    written = Some(ndiv);
                }
                ok
            },
        );
        if let (Some(ndiv), Some(live)) = (written, live_ndiv) {
            *live = ndiv;
        }
        transition
    }
}

impl Default for IdlePstateGovernor {
    fn default() -> Self {
        Self::new()
    }
}

/// Writes the 12-byte `RM_PMU_BOARDOBJGRP_E32` super-header (`_nv017941rm` / `_nv017939rm`).
/// Stock 580.178.04 writes `[0x01, 0xff, class_id, 0x00]` at `+0..+4` (verified in
/// `gv100_pmu_tables::e32_header`; writing `32` at `+1` caused PMU `EXCI 0x11` halt `#353`).
pub fn write_boardobjgrp_e32_header(buf: &mut [u8], class_id: u8, obj_slots: u8, obj_mask: u32) {
    if buf.len() < 12 {
        return;
    }
    buf[0] = 0x01; // RM_PMU_BOARDOBJGRP_TYPE_E32
    buf[1] = 0xff; // NV2080_CTRL_BOARDOBJGRP_CLASS_ID_INVALID (stock 580.178.04)
    buf[2] = class_id;
    buf[3] = 0x00;
    crate::le::idx::put_u16(buf, 4, u16::from(obj_slots));
    buf[6] = 0x00; // flags (0 = full CMD_SET)
    buf[7] = 0x00;
    crate::le::idx::put_u32(buf, 8, obj_mask);
}

/// Builds a `RM_PMU_UNIT_PMGR` `BOARDOBJ_GRP_CMD` RPC (`_nv012207rm`, `0x14` bytes).
pub fn build_boardobjgrp_set_rpc(class_id: u8) -> [u8; RPC_SIZE_BOARDOBJGRP_CMD] {
    let mut rpc = [0u8; RPC_SIZE_BOARDOBJGRP_CMD];
    rpc[0] = 0x00;
    rpc[1] = UNIT_PMGR;
    rpc[2] = FUNC_BOARDOBJ_GRP_CMD;
    rpc[0x10] = class_id;
    rpc[0x11] = 0x00; // bCopyOut = false (CMD_SET)
    rpc
}

/// Builds a `RM_PMU_RPC_ID_PMGR_LOAD` RPC (`_nv051627rm` `0x6abe2a0`, `0x14` bytes).
pub fn build_pmgr_load_rpc(patch_mask: u32) -> [u8; RPC_SIZE_PMGR_LOAD] {
    let mut rpc = [0u8; RPC_SIZE_PMGR_LOAD];
    rpc[0] = 0x00;
    rpc[1] = UNIT_PMGR;
    rpc[2] = FUNC_PMGR_LOAD;
    crate::le::idx::put_u32(&mut rpc, 0x10, patch_mask);
    rpc
}

/// Initializes a `PWR_MONITOR_GET_STATUS` RPC buffer (`_nv051622rm` `0x6abe7e0`, `0x294` bytes).
///
/// Caller supplies a heap/struct-backed buffer to keep kernel stack usage well below 1,024 bytes.
pub fn init_pwr_monitor_status_rpc(
    rpc: &mut [u8; RPC_SIZE_PWR_MONITOR_GET_STATUS],
    chan_mask: u32,
) {
    crate::le::idx::zero(rpc);
    rpc[0] = 0x00;
    rpc[1] = UNIT_PMGR;
    rpc[2] = FUNC_PWR_MONITOR_GET_STATUS;
    crate::le::idx::put_u32(rpc, 0x10, chan_mask);
}

/// Decodes channel `channel_idx` (0..32) from a completed `PWR_MONITOR_GET_STATUS` reply buffer.
pub fn parse_pwr_channel_status(
    rpc: &[u8; RPC_SIZE_PWR_MONITOR_GET_STATUS],
    channel_idx: usize,
) -> Option<PwrChannelReading> {
    if channel_idx >= PWR_MONITOR_MAX_CHANNELS {
        return None;
    }
    let off = 0x14 + channel_idx * PWR_CHANNEL_STATUS_BYTES;
    if off + 12 > rpc.len() {
        return None;
    }
    let pwr_avg_mw = crate::le::idx::u32(rpc, off);
    let volt_avg_uv = crate::le::idx::u32(rpc, off + 4);
    let curr_avg_ma = crate::le::idx::u32(rpc, off + 8);
    Some(PwrChannelReading {
        pwr_avg_mw,
        volt_avg_uv,
        curr_avg_ma,
    })
}

/// Configures GV100 hardware PMU idle counters 0 (total), 1 (GR/compute), and 2 (FB/memory).
///
/// The compute counter has stock's three GV100 mask words, in stock's order.
pub fn init_hw_idle_counters<R: RegisterIo>(regs: &mut R) {
    // Counter 0: total reference cycles (always counting).
    let _ = regs.write32(PMU_IDLE_MASK_BASE, 0);
    let _ = regs.write32(PMU_IDLE_CTRL_BASE, PMU_IDLE_CTRL_ALWAYS);
    let _ = regs.write32(PMU_IDLE_COUNT_BASE, PMU_IDLE_COUNT_RESET);

    // Counter 1: GR / Compute busy cycles.
    let _ = regs.write32(PMU_IDLE_MASK_BASE + PMU_IDLE_STRIDE, IDLE_MASK_GR);
    let _ = regs.write32(
        PMU_IDLE_MASK_1_BASE + PMU_IDLE_MASK_1_STRIDE,
        IDLE_MASK_1_GR,
    );
    let _ = regs.write32(
        PMU_IDLE_MASK_2_BASE + PMU_IDLE_MASK_2_STRIDE,
        IDLE_MASK_2_GR,
    );
    let _ = regs.write32(PMU_IDLE_CTRL_BASE + PMU_IDLE_STRIDE, PMU_IDLE_CTRL_BUSY);
    let _ = regs.write32(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, PMU_IDLE_COUNT_RESET);

    // Counter 2: FB / LTC memory busy cycles.
    let _ = regs.write32(PMU_IDLE_MASK_BASE + 2 * PMU_IDLE_STRIDE, IDLE_MASK_FB);
    let _ = regs.write32(PMU_IDLE_CTRL_BASE + 2 * PMU_IDLE_STRIDE, PMU_IDLE_CTRL_BUSY);
    let _ = regs.write32(
        PMU_IDLE_COUNT_BASE + 2 * PMU_IDLE_STRIDE,
        PMU_IDLE_COUNT_RESET,
    );
}

/// Starts the idle counters of the video engines that this GPU has (`VIDEO_IDLE` order).
///
/// Stock writes a second and a third mask word only for its compute counter, and on GV100 that is
/// counter 3 (`0x10aa4c`, `0x10a84c`). Here counter 3 is NVDEC. The words are cleared, so that
/// values that stock left there cannot add copy engine work to a video counter.
pub fn init_video_idle_counters<R: RegisterIo>(regs: &mut R, present: [bool; 4]) {
    for ((i, mask), present) in VIDEO_IDLE.into_iter().zip(present) {
        let at = i * PMU_IDLE_STRIDE;
        let _ = regs.write32(PMU_IDLE_MASK_BASE + at, if present { mask } else { 0 });
        let _ = regs.write32(PMU_IDLE_MASK_1_BASE + i * PMU_IDLE_MASK_1_STRIDE, 0);
        let _ = regs.write32(PMU_IDLE_MASK_2_BASE + i * PMU_IDLE_MASK_2_STRIDE, 0);
        let _ = regs.write32(PMU_IDLE_CTRL_BASE + at, PMU_IDLE_CTRL_BUSY);
        let _ = regs.write32(PMU_IDLE_COUNT_BASE + at, PMU_IDLE_COUNT_RESET);
    }
}

/// Busy percentage of the video engines in the last sample; `None` = not measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoUtil {
    pub encoder: Option<u32>,
    pub decoder: Option<u32>,
}

/// One 1 Hz sample of the idle counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwUtil {
    pub gpu_pct: u32,
    pub mem_pct: u32,
    pub video: VideoUtil,
}

/// Reads the video counters against counter 0, without a reset. As in stock (`_nv014883rm`) the
/// encoder value is the mean of the NVENC engines. An engine with mask 0 (absent, see
/// [`init_video_idle_counters`]) is left out. If the reading of another one fails, there is no
/// encoder value: the mean of the rest would look like a full measurement.
pub fn peek_video_idle_counters<R: RegisterIo>(regs: &mut R) -> VideoUtil {
    let total = match regs.read32(PMU_IDLE_COUNT_BASE) {
        Ok(raw) if !is_pri_fault_word(raw) => (raw & PMU_IDLE_COUNT_MASK) / 100,
        _ => 0,
    };
    if total == 0 {
        return VideoUtil::default();
    }
    // `Ok(None)`: the GPU does not have the engine. `Err`: its reading failed.
    let mut busy = |engine: usize| -> Result<Option<u32>, ()> {
        let (counter, mask) = VIDEO_IDLE[engine];
        let at = counter * PMU_IDLE_STRIDE;
        match regs.read32(PMU_IDLE_MASK_BASE + at) {
            Ok(0) => return Ok(None),
            Ok(word) if word == mask => {}
            _ => return Err(()),
        }
        match regs.read32(PMU_IDLE_COUNT_BASE + at) {
            Ok(raw) if !is_pri_fault_word(raw) => {
                Ok(Some(((raw & PMU_IDLE_COUNT_MASK) / total).min(100)))
            }
            _ => Err(()),
        }
    };
    let decoder = busy(0).unwrap_or(None);
    let mut mean = || {
        let (mut sum, mut engines) = (0, 0);
        for engine in 1..VIDEO_IDLE.len() {
            if let Some(pct) = busy(engine)? {
                sum += pct;
                engines += 1;
            }
        }
        Ok::<_, ()>((engines != 0).then(|| sum / engines))
    };
    VideoUtil {
        encoder: mean().unwrap_or(None),
        decoder,
    }
}

/// Graphics/copy busy time since the last read from counter 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BusyWatch(Option<u32>);
impl Default for BusyWatch {
    fn default() -> Self {
        Self(Some(0))
    }
}
impl BusyWatch {
    const COUNTS_PER_US: u32 = 540; // 540 MHz counter (112.2M counts in 208 ms on two Quadros).
    /// Microseconds worked (>= 1 if any). Failed reads return a full tick and drop the baseline.
    pub fn work_us_since_last<R: RegisterIo>(&mut self, regs: &mut R) -> u32 {
        let now = match read_busy_count(regs, 1) {
            Some(now) => now,
            None => {
                self.0 = None;
                return super::thermal_power::TickPace::NORMAL_TICK_US;
            }
        };
        let Some(prev) = self.0.replace(now) else {
            return 0;
        };
        (now - if now < prev { 0 } else { prev }).div_ceil(Self::COUNTS_PER_US)
    }
    /// Collects busy time since the last read, then resets the hardware idle counters.
    pub fn reset_hw_idle_counters<R: RegisterIo>(&mut self, regs: &mut R) -> u32 {
        let extra = self.work_us_since_last(regs);
        if reset_hw_idle_counters(regs) {
            self.0 = Some(0);
        }
        extra
    }
}

fn read_busy_count<R: RegisterIo>(regs: &mut R, counter: u32) -> Option<u32> {
    let raw = regs
        .read32(PMU_IDLE_COUNT_BASE + counter * PMU_IDLE_STRIDE)
        .ok()?;
    (!is_pri_fault_word(raw)).then_some(raw & PMU_IDLE_COUNT_MASK)
}

/// Detects local GR/CE activity and incoming NVLink memory traffic in P8.
/// Counter advances capture even transfers that finish between polls.
#[derive(Default)]
pub struct IdleWakeWatch([Option<u32>; 2]);

impl IdleWakeWatch {
    fn sample<R: RegisterIo>(&mut self, regs: &mut R) -> [Option<u32>; 2] {
        let counts = [read_busy_count(regs, 1), read_busy_count(regs, 2)];
        core::mem::replace(&mut self.0, counts)
    }

    pub fn rebaseline<R: RegisterIo>(&mut self, regs: &mut R) {
        self.sample(regs);
    }

    pub fn activity<R: RegisterIo>(&mut self, regs: &mut R) -> bool {
        let previous = self.sample(regs);
        previous
            .into_iter()
            .zip(self.0)
            .any(|pair| matches!(pair, (Some(old), Some(new)) if new > old))
    }
}

/// Raw + percentage sample of GV100 hardware PMU idle counters 0 (total), 1 (GR), and 2 (FB).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwIdleSample {
    pub gpu_pct: u32,
    pub mem_pct: u32,
    pub raw_gr_busy: u32,
    pub raw_fb_busy: u32,
}

impl HwIdleSample {
    /// True only when both raw hardware busy cycle counters were strictly zero across the
    /// entire sampling window (never relying on `< 1%` integer truncation).
    #[inline]
    pub const fn is_strictly_idle(self) -> bool {
        self.raw_gr_busy == 0 && self.raw_fb_busy == 0
    }
}

/// Reads GV100 hardware PMU idle counters (raw busy counts and rounded percentages)
/// **without** resetting them. Callers performing a quiescence-gated operation can defer
/// [`reset_hw_idle_counters`] until after the gated write so no busy cycles are lost in
/// a read-to-reset blind window.
pub fn peek_hw_idle_counters<R: RegisterIo>(regs: &mut R) -> Option<HwIdleSample> {
    let raw_total = regs.read32(PMU_IDLE_COUNT_BASE).ok()?;
    let raw_gr_busy = read_busy_count(regs, 1)?;
    let raw_fb_busy = read_busy_count(regs, 2)?;
    if is_pri_fault_word(raw_total) {
        return None;
    }
    let total = raw_total & PMU_IDLE_COUNT_MASK;
    let denom = total / 100;
    if denom == 0 {
        return None;
    }
    let gpu_pct = (raw_gr_busy / denom).min(100);
    let mem_pct = (raw_fb_busy / denom).min(100);
    Some(HwIdleSample {
        gpu_pct,
        mem_pct,
        raw_gr_busy,
        raw_fb_busy,
    })
}

/// Resets GV100 hardware PMU idle counters 0 (total), 1 (GR), 2 (FB) and the video counters for
/// the next 1 Hz window. Returns whether counter 1's reset succeeded.
pub fn reset_hw_idle_counters<R: RegisterIo>(regs: &mut R) -> bool {
    let mut gr_ok = false;
    for i in (0..3).chain(VIDEO_IDLE.map(|(counter, _)| counter)) {
        let res = regs.write32(
            PMU_IDLE_COUNT_BASE + i * PMU_IDLE_STRIDE,
            PMU_IDLE_COUNT_RESET,
        );
        gr_ok |= i == 1 && res.is_ok();
    }
    gr_ok
}

/// Samples GV100 hardware PMU idle counters (both raw busy counts and rounded percentages)
/// and resets them for the next interval.
///
/// Returns `None` if counters are uninitialized/inaccessible or total cycles `< 100`.
pub fn sample_hw_idle_counters<R: RegisterIo>(regs: &mut R) -> Option<HwIdleSample> {
    let sample = peek_hw_idle_counters(regs)?;
    reset_hw_idle_counters(regs);
    Some(sample)
}

/// Non-destructive check that both live GR and FB/LTC hardware busy counters have recorded
/// zero busy cycles since the last counter reset.
pub fn hw_idle_counters_zero<R: RegisterIo>(regs: &mut R) -> bool {
    let Some(gr) = read_busy_count(regs, 1) else {
        return false;
    };
    let fb = read_busy_count(regs, 2);
    gr == 0 && fb == Some(0)
}

/// Samples GV100 hardware PMU idle counters and resets them for the next interval.
///
/// Returns `Some((gpu_util_pct, mem_util_pct))` in `0..=100` when the total reference counter
/// has advanced (`>= 100` cycles), or `None` if counters are uninitialized/inaccessible.
pub fn sample_hw_idle_utilization<R: RegisterIo>(regs: &mut R) -> Option<(u32, u32)> {
    sample_hw_idle_counters(regs).map(|s| (s.gpu_pct, s.mem_pct))
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use nv_rs_abi::NvStatus;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct MockRegs {
        map: BTreeMap<u32, u32>,
    }

    #[test]
    fn p8_wakes_on_copy_and_peer_memory_busy_counts_between_slow_ticks() {
        for counter in [1, 2] {
            let mut regs = MockRegs::default();
            let mut gov = IdlePstateGovernor::new();
            let mut watch = IdleWakeWatch::default();
            let busy_reg = PMU_IDLE_COUNT_BASE + counter * PMU_IDLE_STRIDE;
            regs.map.insert(busy_reg, 9);
            assert_eq!(gov.tick(true, 1, 0), Some(IdlePstateMode::LowPower));
            assert!(!watch.activity(&mut regs));
            regs.map.insert(busy_reg, 10);
            assert_eq!(
                gov.tick_with_clock_paced(
                    true,
                    1,
                    0,
                    watch.activity(&mut regs),
                    40,
                    172,
                    false,
                    |mode, ndiv| (mode, ndiv) == (IdlePstateMode::Active, 172)
                ),
                Some(IdlePstateMode::Active),
            );
            assert!(!watch.activity(&mut regs));
            regs.map.insert(busy_reg, 1);
            assert!(!watch.activity(&mut regs));
            regs.map.insert(busy_reg, PMU_IDLE_COUNT_RESET);
            assert!(!watch.activity(&mut regs));
            regs.map.insert(busy_reg, 0xbadf_1000);
            assert!(!watch.activity(&mut regs));
        }
    }

    impl RegisterIo for MockRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(*self.map.get(&offset).unwrap_or(&0))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.map.insert(offset, value);
            Ok(())
        }
    }

    #[test]
    fn parses_live_v100_sxm2_pwr_devices_fixture() {
        // Exact bytes from 0000:1a:00.0 PROM 0x33e04 (BIT P[10], ver=0x20, hsz=8, esz=21, ecnt=7).
        let mut tbl = [0u8; 8 + 7 * 21];
        tbl[..8].copy_from_slice(&[0x20, 0x08, 0x15, 0x07, 0, 0, 0, 0]);
        // Entry 0: type=0x01, i2c=0x00, param0=0x00000001
        tbl[8..14].copy_from_slice(&[0x01, 0x00, 0x01, 0x00, 0x00, 0x00]);
        // Entry 6: type=0x02 (BA), i2c=0x09, param0=0x0f000001
        let e6 = 8 + 6 * 21;
        tbl[e6..e6 + 6].copy_from_slice(&[0x02, 0x09, 0x01, 0x00, 0x00, 0x0f]);

        let mut out = [VbiosPwrDevice {
            index: 0,
            dev_type: 0,
            i2c_dev_idx: 0,
            param0: 0,
        }; 8];
        let n = parse_vbios_pwr_devices(&tbl, &mut out);
        assert_eq!(n, 2);
        assert_eq!(out[0].index, 0);
        assert_eq!(out[0].dev_type, 0x01);
        assert_eq!(out[1].index, 6);
        assert_eq!(out[1].dev_type, 0x02);
    }

    #[test]
    fn parses_pwr_monitor_get_status_rpc_reply() {
        let mut rpc = [0u8; RPC_SIZE_PWR_MONITOR_GET_STATUS];
        init_pwr_monitor_status_rpc(&mut rpc, 0x81);
        assert_eq!(rpc[1], UNIT_PMGR);
        assert_eq!(rpc[2], FUNC_PWR_MONITOR_GET_STATUS);
        assert_eq!(
            u32::from_le_bytes(rpc[0x10..0x14].try_into().unwrap()),
            0x81
        );

        // Populate channel 7 (TOTAL_BOARD): 245,500 mW, 12,000,000 uV, 20,458 mA.
        let ch7 = 0x14 + 7 * PWR_CHANNEL_STATUS_BYTES;
        rpc[ch7..ch7 + 4].copy_from_slice(&245_500u32.to_le_bytes());
        rpc[ch7 + 4..ch7 + 8].copy_from_slice(&12_000_000u32.to_le_bytes());
        rpc[ch7 + 8..ch7 + 12].copy_from_slice(&20_458u32.to_le_bytes());

        let r = parse_pwr_channel_status(&rpc, 7).unwrap();
        assert_eq!(r.pwr_avg_mw, 245_500);
        assert_eq!(r.volt_avg_uv, 12_000_000);
        assert_eq!(r.curr_avg_ma, 20_458);
    }

    #[test]
    fn hw_idle_counters_compute_exact_gpu_and_mem_pct() {
        let mut regs = MockRegs {
            map: BTreeMap::new(),
        };
        init_hw_idle_counters(&mut regs);
        assert_eq!(regs.map[&PMU_IDLE_CTRL_BASE], PMU_IDLE_CTRL_ALWAYS);
        assert_eq!(
            regs.map[&(PMU_IDLE_MASK_BASE + PMU_IDLE_STRIDE)],
            IDLE_MASK_GR
        );
        assert_eq!(
            regs.map[&(PMU_IDLE_MASK_BASE + 2 * PMU_IDLE_STRIDE)],
            IDLE_MASK_FB
        );

        // Simulate 1,000,000 total cycles, 870,000 GR busy, 620,000 FB busy.
        regs.map.insert(PMU_IDLE_COUNT_BASE, 1_000_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 870_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + 2 * PMU_IDLE_STRIDE, 620_000);

        let (gpu, mem) = sample_hw_idle_utilization(&mut regs).unwrap();
        assert_eq!(gpu, 87);
        assert_eq!(mem, 62);
        // Verify all three counters were reset with bit 31.
        assert_eq!(regs.map[&PMU_IDLE_COUNT_BASE], PMU_IDLE_COUNT_RESET);
        assert_eq!(
            regs.map[&(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE)],
            PMU_IDLE_COUNT_RESET
        );
        assert_eq!(
            regs.map[&(PMU_IDLE_COUNT_BASE + 2 * PMU_IDLE_STRIDE)],
            PMU_IDLE_COUNT_RESET
        );
    }

    /// A counter counts while one of the signals in its three mask words is busy. That is the
    /// model of this test, not a hardware result.
    struct MaskedBusyRegs {
        map: BTreeMap<u32, u32>,
        signals: [u32; 3],
    }

    impl RegisterIo for MaskedBusyRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let i = match offset {
                PMU_IDLE_COUNT_BASE => return Ok(1_000_000),
                0x10_a518 | 0x10_a528 | 0x10_a538 | 0x10_a558 | 0x10_a568 | 0x10_a578 => {
                    (offset - PMU_IDLE_COUNT_BASE) / 0x10
                }
                _ => return Ok(*self.map.get(&offset).unwrap_or(&0)),
            };
            let words = [0x10_a504 + 0x10 * i, 0x10_aa34 + 8 * i, 0x10_a840 + 4 * i];
            let busy = words
                .iter()
                .zip(self.signals)
                .any(|(reg, signal)| self.map.get(reg).unwrap_or(&0) & signal != 0);
            Ok(if busy { 1_000_000 } else { 0 })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.map.insert(offset, value);
            Ok(())
        }
    }

    #[test]
    fn gv100_compute_counter_has_the_three_mask_words_of_stock() {
        let mut regs = MockRegs {
            map: BTreeMap::new(),
        };
        init_hw_idle_counters(&mut regs);
        // Stock's counter 3 in a V100 trace: 0x10a534, 0x10aa4c, 0x10a84c. Here it is counter 1.
        assert_eq!(regs.map[&0x10_a514], 0x0038_0001);
        assert_eq!(regs.map[&0x10_aa3c], 0x0070_0000);
        assert_eq!(regs.map[&0x10_a844], 0x0000_0007);
    }

    /// Masks: written by stock's `_nv050379rm` for a GV100, and by stock in a V100 trace. Means:
    /// replies of stock's `0x20802087` handler for the same percentages per engine. Both run offline.
    #[test]
    fn gv100_video_counters_measure_as_stock() {
        let regs = || MockRegs {
            map: BTreeMap::new(),
        };
        let mut started = regs();
        init_video_idle_counters(&mut started, [true; 4]);
        for (at, mask) in [
            (0x10_a534, 0x20),
            (0x10_a564, 0x2_0000),
            (0x10_a554, 0x40_0000),
            (0x10_a574, 0x8000),
        ] {
            assert_eq!(started.map[&at], mask);
            assert_eq!(started.map[&(at + 8)] & 3, 2, "counts while busy");
        }
        let fb_alone = 0x10_a544..0x10_a550;
        assert_eq!(started.map.range(fb_alone.clone()).count(), 0);
        let sample = |regs: &mut MockRegs, pct: [u32; 4]| {
            regs.map.insert(0x10_a508, 1_000_000);
            for (at, pct) in [0x10_a538, 0x10_a568, 0x10_a558, 0x10_a578].iter().zip(pct) {
                regs.map.insert(*at, pct * 10_000);
            }
            let video = peek_video_idle_counters(regs);
            (video.decoder, video.encoder)
        };
        for (pct, decoder, encoder) in [
            ([42, 10, 20, 30], 42, 20),
            ([100, 100, 0, 0], 100, 33),
            ([0, 1, 1, 0], 0, 0),
            ([7, 99, 100, 100], 7, 99),
        ] {
            assert_eq!(
                sample(&mut started, pct),
                (Some(decoder), Some(encoder)),
                "{pct:?}"
            );
        }
        // An engine that the GPU does not have is no part of the mean.
        let mut one = regs();
        init_video_idle_counters(&mut one, [false, true, false, false]);
        assert_eq!(sample(&mut one, [5, 60, 0, 0]), (None, Some(60)));
        // One failed NVENC reading (count or mask): no encoder value, not the mean of the others.
        for at in [
            0x10_a568, 0x10_a558, 0x10_a578, 0x10_a564, 0x10_a554, 0x10_a574,
        ] {
            let good = started.map.insert(at, 0xbadf_1100).unwrap();
            let video = peek_video_idle_counters(&mut started);
            assert_eq!((video.decoder, video.encoder), (Some(7), None), "{at:#x}");
            started.map.insert(at, good);
        }
        // No setup, no elapsed time or a failed read: no value.
        assert_eq!(sample(&mut regs(), [5; 4]), (None, None));
        started.map.insert(0x10_a538, 0xbadf_1100);
        assert_eq!(peek_video_idle_counters(&mut started).decoder, None);
        reset_hw_idle_counters(&mut started);
        for at in [0x10_a538, 0x10_a558, 0x10_a568, 0x10_a578] {
            assert_eq!(started.map[&at], 0x8000_0000);
        }
        assert_eq!(started.map.range(fb_alone).count(), 0);
        assert_eq!(peek_video_idle_counters(&mut started), VideoUtil::default());
    }

    #[test]
    fn work_since_last_is_found_also_across_a_reset() {
        let map = BTreeMap::new();
        let (mut r, mut w) = (MockRegs { map }, BusyWatch::default());
        let step = |r: &mut MockRegs, w: &mut BusyWatch, c| {
            *r.map.entry(0x10_a528).or_insert(0) += 9;
            r.map.insert(0x10_a518, c);
            w.work_us_since_last(r)
        };
        let a = [0x8000_0000, 486_000, 486_000, 0x8000_0000, 486_000, 3];
        let b = [3, 0xbadf_1100, u32::MAX, 108_000_000, 108_000_540];
        assert_eq!(a.map(|c| step(&mut r, &mut w, c)), [0, 900, 0, 0, 900, 1]);
        let r2 = b.map(|c| step(&mut r, &mut w, c));
        assert_eq!(r2, [0, 200_000, 200_000, 0, 1]);
        r.map.insert(0x10_a518, 108_027_540);
        assert_eq!(w.reset_hw_idle_counters(&mut r), 50);
        assert_eq!(r.map[&0x10_a518], PMU_IDLE_COUNT_RESET);
        assert_eq!(step(&mut r, &mut w, 5_400), 10);
        struct Fail<'a>(&'a mut MockRegs);
        impl RegisterIo for Fail<'_> {
            fn read32(&mut self, o: u32) -> Result<u32, NvStatus> {
                self.0.read32(o)
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                Err(NvStatus(1))
            }
        }
        r.map.insert(0x10_a518, 64_800_000);
        assert_eq!(w.reset_hw_idle_counters(&mut Fail(&mut r)), 119_990);
        let r3 = [64_800_000, 64_802_700].map(|c| step(&mut r, &mut w, c));
        assert_eq!(r3, [0, 5]);
    }

    #[test]
    fn mask_words_that_stock_left_do_not_count_as_video_work() {
        // Stock's compute counter 3 in a V100 trace, and the same words on counters 5 to 7.
        let left = [(0x10_aa4c, 0x10_a84c), (0x10_aa5c, 0x10_a854)]
            .into_iter()
            .chain([(0x10_aa64, 0x10_a858), (0x10_aa6c, 0x10_a85c)]);
        let mut regs = MaskedBusyRegs {
            map: left.flat_map(|(a, b)| [(a, 0x70_0000), (b, 7)]).collect(),
            // Only copy engines are busy.
            signals: [0x38_0000, 0x70_0000, 7],
        };
        init_video_idle_counters(&mut regs, [true; 4]);
        let idle = VideoUtil {
            encoder: Some(0),
            decoder: Some(0),
        };
        assert_eq!(peek_video_idle_counters(&mut regs), idle);
    }

    #[test]
    fn a_long_copy_on_any_engine_does_not_step_down() {
        let engines = (19..22)
            .map(|bit| [1 << bit, 0, 0])
            .chain((20..23).map(|bit| [0, 1 << bit, 0]))
            .chain((0..3).map(|bit| [0, 0, 1 << bit]));
        for signals in engines.chain([[0; 3]]) {
            let mut regs = MaskedBusyRegs {
                map: BTreeMap::new(),
                signals,
            };
            init_hw_idle_counters(&mut regs);
            let mut gov = IdlePstateGovernor::new();
            for _ in 0..8 {
                let sample = sample_hw_idle_counters(&mut regs).unwrap();
                let _ = gov.tick(true, 5, sample.gpu_pct);
            }
            // Only the card with no busy engine steps down after the 5 s delay.
            let low = gov.mode() == IdlePstateMode::LowPower;
            assert_eq!(low, signals == [0; 3], "{signals:x?}");
        }
    }

    #[test]
    fn idle_pstate_governor_steps_down_after_delay_and_wakes_immediately() {
        let mut gov = IdlePstateGovernor::new();
        assert_eq!(gov.mode(), IdlePstateMode::Active);
        assert_eq!(gov.tick(false, 2, 0), None);
        assert_eq!(gov.tick(true, 3, 0), None);
        assert_eq!(gov.tick(true, 3, 0), None);
        assert_eq!(gov.tick(true, 3, 0), Some(IdlePstateMode::LowPower));
        assert_eq!(gov.mode(), IdlePstateMode::LowPower);
        // Any activity wakes immediately back to Active.
        assert_eq!(gov.tick(true, 3, 1), Some(IdlePstateMode::Active));
        assert_eq!(gov.mode(), IdlePstateMode::Active);
        assert_eq!(gov.transitions(), 2);
        assert_eq!(gov.total_idle_secs(), 1);
    }

    #[test]
    fn idle_pstate_governor_stress_120_cycles_activity_wake_and_gpc_clamp() {
        assert_eq!(idle_gpc_ndiv_for_khz(0), IDLE_PSTATE_DEFAULT_NDIV);
        assert_eq!(idle_gpc_ndiv_for_khz(100_000), IDLE_PSTATE_MIN_NDIV);
        assert_eq!(idle_gpc_ndiv_for_khz(405_000), IDLE_PSTATE_MIN_NDIV);
        assert_eq!(
            IDLE_PSTATE_MIN_NDIV,
            crate::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV
        );
        assert_eq!(idle_gpc_ndiv_for_khz(555_000), 74);
        assert_eq!(idle_gpc_ndiv_for_khz(900_000), 120);
        assert_eq!(idle_gpc_ndiv_for_khz(3_000_000), IDLE_PSTATE_MAX_NDIV);
        assert_eq!(idle_gpc_ndiv_for_khz(u32::MAX), IDLE_PSTATE_MAX_NDIV);

        let mut gov = IdlePstateGovernor::new();
        for _ in 0..120 {
            // delay_secs == 0 clamps to 1 tick.
            assert_eq!(
                gov.tick_with_activity(true, 0, 0, false),
                Some(IdlePstateMode::LowPower)
            );
            // Extra idle second increments total_idle_secs without re-emitting transition.
            assert_eq!(gov.tick_with_activity(true, 0, 0, false), None);
            // Immediate wake via channel/RM activity even when hw_util == 0.
            assert_eq!(
                gov.tick_with_activity(true, 0, 0, true),
                Some(IdlePstateMode::Active)
            );
        }
        assert_eq!(gov.transitions(), 240);
        assert_eq!(gov.total_idle_secs(), 240);
        assert_eq!(gov.current_idle_secs(), 0);

        // Disabling idle_pstate while in LowPower restores Active immediately.
        assert_eq!(
            gov.tick_with_activity(true, 1, 0, false),
            Some(IdlePstateMode::LowPower)
        );
        assert_eq!(
            gov.tick_with_activity(false, 1, 0, false),
            Some(IdlePstateMode::Active)
        );
        assert_eq!(gov.mode(), IdlePstateMode::Active);

        // Failed clock programming must NOT commit LowPower; once it succeeds,
        // live changes to idle_pstate_gpc_khz apply while staying in LowPower.
        let mut tx = IdlePstateGovernor::new();
        let mut applied = std::vec::Vec::new();
        assert_eq!(
            tx.tick_with_clock(true, 1, 0, false, 74, 172, |_, _| false),
            None
        );
        assert_eq!(tx.mode(), IdlePstateMode::Active);
        assert_eq!(tx.transitions(), 0);
        assert_eq!(
            tx.tick_with_clock(true, 1, 0, false, 74, 172, |m, n| {
                applied.push((m, n));
                true
            }),
            Some(IdlePstateMode::LowPower)
        );
        assert_eq!(tx.mode(), IdlePstateMode::LowPower);
        assert_eq!(tx.applied_idle_ndiv(), Some(74));
        // Updating idle floor to 100 while already in LowPower re-applies immediately.
        assert_eq!(
            tx.tick_with_clock(true, 1, 0, false, 100, 172, |m, n| {
                applied.push((m, n));
                true
            }),
            None
        );
        assert_eq!(tx.applied_idle_ndiv(), Some(100));
        // Same idle floor on subsequent tick does not reprogram clock.
        assert_eq!(
            tx.tick_with_clock(true, 1, 0, false, 100, 172, |m, n| {
                applied.push((m, n));
                true
            }),
            None
        );
        assert_eq!(
            applied.as_slice(),
            &[
                (IdlePstateMode::LowPower, 74),
                (IdlePstateMode::LowPower, 100)
            ]
        );
    }

    #[test]
    fn idle_target_volt_uses_p8_only_for_p8_clocks() {
        // Default 300 MHz (40) and 555 MHz (74) use 650 mV P8 rail.
        assert_eq!(idle_target_volt_uv(40, 625_000, 950_000), 650_000);
        assert_eq!(idle_target_volt_uv(74, 625_000, 950_000), 650_000);
        // High explicit idle override (1290 MHz / 172) keeps its calibrated 750 mV rail.
        assert_eq!(idle_target_volt_uv(172, 625_000, 950_000), 750_000);
    }

    #[test]
    fn lock_reconcile_without_elapsed_second_does_not_inflate_idle_counters() {
        let mut gov = IdlePstateGovernor::new();
        let mut live = 190u16;
        let mut applied = std::vec::Vec::new();

        // Repeated out-of-cadence lock updates while Active must NOT advance idle_secs or enter LowPower.
        for _ in 0..10 {
            assert_eq!(
                gov.tick_tracking_live_ndiv_paced(
                    true,
                    5,
                    0,
                    false,
                    40,
                    190,
                    false,
                    Some(&mut live),
                    |m, n| {
                        applied.push((m, n));
                        true
                    },
                ),
                None
            );
        }
        assert_eq!(gov.mode(), IdlePstateMode::Active);
        assert_eq!(gov.current_idle_secs(), 0);
        assert_eq!(gov.total_idle_secs(), 0);
        assert!(applied.is_empty());

        // True 1 Hz ticks enter LowPower after 5 seconds.
        for s in 1..=5 {
            let res = gov.tick_tracking_live_ndiv_paced(
                true,
                5,
                0,
                false,
                40,
                190,
                true,
                Some(&mut live),
                |m, n| {
                    applied.push((m, n));
                    true
                },
            );
            assert_eq!(
                res,
                if s == 5 {
                    Some(IdlePstateMode::LowPower)
                } else {
                    None
                }
            );
        }
        assert_eq!(gov.mode(), IdlePstateMode::LowPower);
        assert_eq!(gov.total_idle_secs(), 1);
        assert_eq!(live, 40);

        // Out-of-cadence lock updates in LowPower re-apply changed idle_ndiv without inflating counters.
        for target in [60u16, 48, 60] {
            assert_eq!(
                gov.tick_tracking_live_ndiv_paced(
                    true,
                    5,
                    0,
                    false,
                    target,
                    190,
                    false,
                    Some(&mut live),
                    |m, n| {
                        applied.push((m, n));
                        true
                    },
                ),
                None
            );
        }
        assert_eq!(gov.total_idle_secs(), 1);
        assert_eq!(gov.current_idle_secs(), 5);
        assert_eq!(live, 60);

        // A high-floor lock (`enabled = false`) still wakes immediately off-cadence.
        assert_eq!(
            gov.tick_tracking_live_ndiv_paced(
                false,
                5,
                0,
                false,
                60,
                160,
                false,
                Some(&mut live),
                |m, n| {
                    applied.push((m, n));
                    true
                },
            ),
            Some(IdlePstateMode::Active)
        );
        assert_eq!(gov.mode(), IdlePstateMode::Active);
        assert_eq!(gov.current_idle_secs(), 0);
        assert_eq!(live, 160);
        assert_eq!(
            applied.as_slice(),
            &[
                (IdlePstateMode::LowPower, 40),
                (IdlePstateMode::LowPower, 60),
                (IdlePstateMode::LowPower, 48),
                (IdlePstateMode::LowPower, 60),
                (IdlePstateMode::Active, 160),
            ]
        );
    }

    const MAXWELL_ORIG_IDLE: [(u32, u32); 5] = [
        (0x0000_0011, 0x0000_0100),
        (0x0000_0022, 0x0000_0201),
        (0x0000_0033, 0x0000_0400),
        (0x0000_0044, 0x0000_0801),
        (0x0000_0055, 0x0000_1002),
    ];

    fn seed_maxwell_idle_regs(map: &mut BTreeMap<u32, u32>, orig: &[(u32, u32); 5]) {
        for (i, &(mask, ctrl)) in orig.iter().enumerate() {
            let off = (i as u32) * PMU_IDLE_STRIDE;
            map.insert(PMU_IDLE_MASK_BASE + off, mask);
            map.insert(PMU_IDLE_CTRL_BASE + off, ctrl);
        }
    }

    #[test]
    fn maxwell_hw_idle_counters_init_sample_and_restore() {
        let mut regs = MockRegs {
            map: BTreeMap::new(),
        };
        seed_maxwell_idle_regs(&mut regs.map, &MAXWELL_ORIG_IDLE);

        let MaxwellIdleInit::Active(mut saved) = init_maxwell_hw_idle_counters(&mut regs) else {
            panic!("init should succeed");
        };
        assert!(!saved.reset_pending());
        let want_masks = [
            0,
            IDLE_MASK_MAXWELL_GR,
            IDLE_MASK_MAXWELL_FB,
            IDLE_MASK_MAXWELL_NVDEC,
            IDLE_MASK_MAXWELL_NVENC0,
        ];
        for (i, &want_mask) in want_masks.iter().enumerate() {
            let off = (i as u32) * PMU_IDLE_STRIDE;
            let want_mode = if i == 0 {
                PMU_IDLE_CTRL_ALWAYS
            } else {
                PMU_IDLE_CTRL_BUSY
            };
            assert_eq!(regs.map[&(PMU_IDLE_MASK_BASE + off)], want_mask);
            assert_eq!(
                regs.map[&(PMU_IDLE_CTRL_BASE + off)],
                (MAXWELL_ORIG_IDLE[i].1 & !3) | want_mode
            );
            assert_eq!(regs.map[&(PMU_IDLE_COUNT_BASE + off)], PMU_IDLE_COUNT_RESET);
        }
        assert!(!regs.map.contains_key(&PMU_IDLE_MASK_1_BASE));
        assert!(!regs.map.contains_key(&PMU_IDLE_MASK_2_BASE));

        regs.map.insert(PMU_IDLE_COUNT_BASE, 1_000_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 740_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + 2 * PMU_IDLE_STRIDE, 250_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + 3 * PMU_IDLE_STRIDE, 120_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + 4 * PMU_IDLE_STRIDE, 1_500_000);
        let MaxwellIdleSample::Sample(sample, video, total) =
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved)
        else {
            panic!("sample should succeed");
        };
        assert!(!saved.reset_pending());
        assert_eq!(total, 1_000_000);
        assert_eq!(
            sample,
            HwIdleSample {
                gpu_pct: 74,
                mem_pct: 25,
                raw_gr_busy: 740_000,
                raw_fb_busy: 250_000,
            }
        );
        assert_eq!(
            video,
            VideoUtil {
                encoder: Some(100),
                decoder: Some(12),
            }
        );
        for i in 0..5u32 {
            assert_eq!(
                regs.map[&(PMU_IDLE_COUNT_BASE + i * PMU_IDLE_STRIDE)],
                PMU_IDLE_COUNT_RESET
            );
        }

        // Small valid windows (100 <= total < 1000) must not skew upward from integer truncation.
        regs.map.insert(PMU_IDLE_COUNT_BASE, 150);
        regs.map.insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 75);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + 2 * PMU_IDLE_STRIDE, 30);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + 3 * PMU_IDLE_STRIDE, 0);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + 4 * PMU_IDLE_STRIDE, 0);
        assert!(matches!(
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved),
            MaxwellIdleSample::Sample(
                HwIdleSample {
                    gpu_pct: 50,
                    mem_pct: 20,
                    ..
                },
                _,
                150
            )
        ));
        regs.map.insert(PMU_IDLE_COUNT_BASE, 199);
        regs.map.insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 100);
        assert!(matches!(
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved),
            MaxwellIdleSample::Sample(HwIdleSample { gpu_pct: 50, .. }, _, 199)
        ));

        assert!(restore_maxwell_hw_idle_counters(&mut regs, &saved));
        for (i, &(mask, ctrl)) in MAXWELL_ORIG_IDLE.iter().enumerate() {
            let off = (i as u32) * PMU_IDLE_STRIDE;
            assert_eq!(regs.map[&(PMU_IDLE_MASK_BASE + off)], mask);
            assert_eq!(regs.map[&(PMU_IDLE_CTRL_BASE + off)], ctrl);
        }
    }

    #[test]
    fn maxwell_hw_idle_counters_reject_bad_reads_and_small_window() {
        let mut regs = MockRegs {
            map: BTreeMap::new(),
        };
        regs.map
            .insert(PMU_IDLE_MASK_BASE + 3 * PMU_IDLE_STRIDE, 0xbadf_5000);
        assert_eq!(
            init_maxwell_hw_idle_counters(&mut regs),
            MaxwellIdleInit::NotConfigured
        );
        assert!(!regs.map.contains_key(&PMU_IDLE_COUNT_BASE));

        regs.map.clear();
        let MaxwellIdleInit::Active(mut saved) = init_maxwell_hw_idle_counters(&mut regs) else {
            panic!("init should succeed");
        };
        regs.map.insert(PMU_IDLE_COUNT_BASE, 99);
        regs.map.insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 50);
        assert_eq!(
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved),
            MaxwellIdleSample::KeepPrevious
        );
        assert_eq!(regs.map[&PMU_IDLE_COUNT_BASE], 99);
        assert_eq!(regs.map[&(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE)], 50);
        assert!(!saved.reset_pending());

        regs.map.insert(PMU_IDLE_COUNT_BASE, 100_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 50_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + 2 * PMU_IDLE_STRIDE, 0xbadf_1234);
        assert_eq!(
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved),
            MaxwellIdleSample::Unavailable
        );
        assert_eq!(regs.map[&PMU_IDLE_COUNT_BASE], 100_000);
        assert!(!saved.reset_pending());
    }

    #[test]
    fn maxwell_hw_idle_counters_handle_write_failures() {
        struct FailingRegs {
            map: BTreeMap<u32, u32>,
            fail_offset: Option<u32>,
            fail_remaining: usize,
        }
        impl RegisterIo for FailingRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(*self.map.get(&offset).unwrap_or(&0))
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if self.fail_offset == Some(offset) && self.fail_remaining > 0 {
                    self.fail_remaining -= 1;
                    return Err(crate::rmapi::status::GENERIC);
                }
                self.map.insert(offset, value);
                Ok(())
            }
        }

        // 1) Init write failures on counter 2 MASK, CTRL, and COUNT reset roll back cleanly.
        for fail_off in [
            PMU_IDLE_MASK_BASE + 2 * PMU_IDLE_STRIDE,
            PMU_IDLE_CTRL_BASE + 2 * PMU_IDLE_STRIDE,
            PMU_IDLE_COUNT_BASE + 2 * PMU_IDLE_STRIDE,
        ] {
            let mut regs = FailingRegs {
                map: BTreeMap::new(),
                fail_offset: Some(fail_off),
                fail_remaining: 1,
            };
            seed_maxwell_idle_regs(&mut regs.map, &MAXWELL_ORIG_IDLE);
            assert_eq!(
                init_maxwell_hw_idle_counters(&mut regs),
                MaxwellIdleInit::NotConfigured
            );
            for (i, &(mask, ctrl)) in MAXWELL_ORIG_IDLE.iter().enumerate() {
                let off = (i as u32) * PMU_IDLE_STRIDE;
                assert_eq!(regs.map[&(PMU_IDLE_MASK_BASE + off)], mask);
                assert_eq!(regs.map[&(PMU_IDLE_CTRL_BASE + off)], ctrl);
            }
        }

        // 1b) Init write failure + rollback write failure returns RollbackFailed(saved) so
        //     park exit can retry restoring the original masks/modes.
        struct FailInitThenRollback {
            map: BTreeMap<u32, u32>,
            ctrl2_failed: bool,
            rb_mask1_failed: bool,
        }
        impl RegisterIo for FailInitThenRollback {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(*self.map.get(&offset).unwrap_or(&0))
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if !self.ctrl2_failed && offset == PMU_IDLE_CTRL_BASE + 2 * PMU_IDLE_STRIDE {
                    self.ctrl2_failed = true;
                    return Err(crate::rmapi::status::GENERIC);
                }
                if self.ctrl2_failed
                    && !self.rb_mask1_failed
                    && offset == PMU_IDLE_MASK_BASE + PMU_IDLE_STRIDE
                {
                    self.rb_mask1_failed = true;
                    return Err(crate::rmapi::status::GENERIC);
                }
                self.map.insert(offset, value);
                Ok(())
            }
        }
        let mut rb_regs = FailInitThenRollback {
            map: BTreeMap::new(),
            ctrl2_failed: false,
            rb_mask1_failed: false,
        };
        seed_maxwell_idle_regs(&mut rb_regs.map, &MAXWELL_ORIG_IDLE);
        let MaxwellIdleInit::RollbackFailed(rb_saved) = init_maxwell_hw_idle_counters(&mut rb_regs)
        else {
            panic!("multi-failure init rollback must retain saved state");
        };
        assert_ne!(
            rb_regs.map[&(PMU_IDLE_MASK_BASE + PMU_IDLE_STRIDE)],
            MAXWELL_ORIG_IDLE[1].0
        );
        assert!(restore_maxwell_hw_idle_counters(&mut rb_regs, &rb_saved));
        for (i, &(mask, ctrl)) in MAXWELL_ORIG_IDLE.iter().enumerate() {
            let off = (i as u32) * PMU_IDLE_STRIDE;
            assert_eq!(rb_regs.map[&(PMU_IDLE_MASK_BASE + off)], mask);
            assert_eq!(rb_regs.map[&(PMU_IDLE_CTRL_BASE + off)], ctrl);
        }

        // 2) Reset write failure marks reset_pending, keeps previous sample, and retries reset.
        let mut regs = FailingRegs {
            map: BTreeMap::new(),
            fail_offset: None,
            fail_remaining: 0,
        };
        seed_maxwell_idle_regs(&mut regs.map, &MAXWELL_ORIG_IDLE);
        let MaxwellIdleInit::Active(mut saved) = init_maxwell_hw_idle_counters(&mut regs) else {
            panic!("init should succeed");
        };
        regs.map.insert(PMU_IDLE_COUNT_BASE, 100_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 50_000);
        regs.fail_offset = Some(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE);
        regs.fail_remaining = 2; // Fails initial reset AND first retry.
        let MaxwellIdleSample::Sample(sample, _, _) =
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved)
        else {
            panic!("clean window succeeds");
        };
        assert_eq!(sample.gpu_pct, 50);
        assert!(saved.reset_pending());

        // First retry still fails -> tainted window returns KeepPrevious, remains pending.
        regs.map.insert(PMU_IDLE_COUNT_BASE, 200_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 190_000);
        assert_eq!(
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved),
            MaxwellIdleSample::KeepPrevious
        );
        assert!(saved.reset_pending());

        // Second retry succeeds -> tainted window returns KeepPrevious, clears pending and resets.
        assert_eq!(
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved),
            MaxwellIdleSample::KeepPrevious
        );
        assert!(!saved.reset_pending());
        for i in 0..5u32 {
            assert_eq!(
                regs.map[&(PMU_IDLE_COUNT_BASE + i * PMU_IDLE_STRIDE)],
                PMU_IDLE_COUNT_RESET
            );
        }

        // Next clean window reports normally.
        regs.map.insert(PMU_IDLE_COUNT_BASE, 100_000);
        regs.map
            .insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 20_000);
        let MaxwellIdleSample::Sample(sample2, _, _) =
            sample_maxwell_hw_idle_counters(&mut regs, &mut saved)
        else {
            panic!("post-retry sample");
        };
        assert_eq!(sample2.gpu_pct, 20);
        assert!(!saved.reset_pending());

        // 3) Restore write failure returns false while still restoring all other registers.
        regs.fail_offset = Some(PMU_IDLE_MASK_BASE + PMU_IDLE_STRIDE);
        regs.fail_remaining = 1;
        assert!(!restore_maxwell_hw_idle_counters(&mut regs, &saved));
        for (i, &(mask, ctrl)) in MAXWELL_ORIG_IDLE.iter().enumerate() {
            let off = (i as u32) * PMU_IDLE_STRIDE;
            if i != 1 {
                assert_eq!(regs.map[&(PMU_IDLE_MASK_BASE + off)], mask);
            } else {
                assert_eq!(regs.map[&(PMU_IDLE_MASK_BASE + off)], IDLE_MASK_MAXWELL_GR);
            }
            assert_eq!(regs.map[&(PMU_IDLE_CTRL_BASE + off)], ctrl);
        }

        // 4) Silently dropped write (write32 returns Ok without updating hardware) returns false
        //    so callers retain the baseline while still restoring every other pair.
        struct DropOneWriteRegs {
            map: BTreeMap<u32, u32>,
            drop_offset: u32,
        }
        impl RegisterIo for DropOneWriteRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(*self.map.get(&offset).unwrap_or(&0))
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset != self.drop_offset {
                    self.map.insert(offset, value);
                }
                Ok(())
            }
        }
        let mut drop_regs = DropOneWriteRegs {
            map: BTreeMap::new(),
            drop_offset: PMU_IDLE_CTRL_BASE + 2 * PMU_IDLE_STRIDE,
        };
        for i in 0..MAXWELL_ORIG_IDLE.len() {
            let off = (i as u32) * PMU_IDLE_STRIDE;
            drop_regs
                .map
                .insert(PMU_IDLE_MASK_BASE + off, IDLE_MASK_MAXWELL_GR);
            drop_regs.map.insert(PMU_IDLE_CTRL_BASE + off, 0xdead_0000);
        }
        assert!(!restore_maxwell_hw_idle_counters(&mut drop_regs, &saved));
        for (i, &(mask, ctrl)) in MAXWELL_ORIG_IDLE.iter().enumerate() {
            let off = (i as u32) * PMU_IDLE_STRIDE;
            assert_eq!(drop_regs.map[&(PMU_IDLE_MASK_BASE + off)], mask);
            if i != 2 {
                assert_eq!(drop_regs.map[&(PMU_IDLE_CTRL_BASE + off)], ctrl);
            } else {
                assert_eq!(drop_regs.map[&(PMU_IDLE_CTRL_BASE + off)], 0xdead_0000);
            }
        }

        // 5) Init rollback that silently drops a write (write32 returns Ok without restoring)
        //    must return RollbackFailed so callers retain the baseline.
        struct DropRollbackRegs {
            map: BTreeMap<u32, u32>,
            ctrl2_failed: bool,
        }
        impl RegisterIo for DropRollbackRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(*self.map.get(&offset).unwrap_or(&0))
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if !self.ctrl2_failed && offset == PMU_IDLE_CTRL_BASE + 2 * PMU_IDLE_STRIDE {
                    self.ctrl2_failed = true;
                    return Err(crate::rmapi::status::GENERIC);
                }
                if self.ctrl2_failed && offset == PMU_IDLE_MASK_BASE + PMU_IDLE_STRIDE {
                    // Silently drop the rollback write while reporting Ok.
                    return Ok(());
                }
                self.map.insert(offset, value);
                Ok(())
            }
        }
        let mut drop_rb_regs = DropRollbackRegs {
            map: BTreeMap::new(),
            ctrl2_failed: false,
        };
        seed_maxwell_idle_regs(&mut drop_rb_regs.map, &MAXWELL_ORIG_IDLE);
        assert!(matches!(
            init_maxwell_hw_idle_counters(&mut drop_rb_regs),
            MaxwellIdleInit::RollbackFailed(_)
        ));

        // 6) Silently dropped counter reset write (Ok without clearing the counter) must keep
        //    reset_pending set so the next tainted window returns KeepPrevious.
        let mut drop_reset_regs = DropOneWriteRegs {
            map: BTreeMap::new(),
            drop_offset: PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE,
        };
        seed_maxwell_idle_regs(&mut drop_reset_regs.map, &MAXWELL_ORIG_IDLE);
        let MaxwellIdleInit::Active(mut drop_saved) =
            init_maxwell_hw_idle_counters(&mut drop_reset_regs)
        else {
            panic!("init should succeed");
        };
        drop_reset_regs.map.insert(PMU_IDLE_COUNT_BASE, 100_000);
        drop_reset_regs
            .map
            .insert(PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE, 50_000);
        let MaxwellIdleSample::Sample(first, _, _) =
            sample_maxwell_hw_idle_counters(&mut drop_reset_regs, &mut drop_saved)
        else {
            panic!("clean window succeeds");
        };
        assert_eq!(first.gpu_pct, 50);
        assert!(drop_saved.reset_pending());
        // Retry still silently drops the reset write -> stays pending, KeepPrevious.
        assert_eq!(
            sample_maxwell_hw_idle_counters(&mut drop_reset_regs, &mut drop_saved),
            MaxwellIdleSample::KeepPrevious
        );
        assert!(drop_saved.reset_pending());
        // Once writes reach hardware again, retry confirms the reset and clears pending.
        drop_reset_regs.drop_offset = u32::MAX;
        assert_eq!(
            sample_maxwell_hw_idle_counters(&mut drop_reset_regs, &mut drop_saved),
            MaxwellIdleSample::KeepPrevious
        );
        assert!(!drop_saved.reset_pending());

        // 7) Silently dropped forward MASK write (Ok without updating hardware) must fail
        //    readback verification and roll back slot 0 instead of returning Active.
        let mut drop_fwd_regs = DropOneWriteRegs {
            map: BTreeMap::new(),
            drop_offset: PMU_IDLE_MASK_BASE + PMU_IDLE_STRIDE,
        };
        seed_maxwell_idle_regs(&mut drop_fwd_regs.map, &MAXWELL_ORIG_IDLE);
        assert!(matches!(
            init_maxwell_hw_idle_counters(&mut drop_fwd_regs),
            MaxwellIdleInit::NotConfigured
        ));
        for (i, &(mask, ctrl)) in MAXWELL_ORIG_IDLE.iter().enumerate() {
            let off = (i as u32) * PMU_IDLE_STRIDE;
            assert_eq!(drop_fwd_regs.map[&(PMU_IDLE_MASK_BASE + off)], mask);
            assert_eq!(drop_fwd_regs.map[&(PMU_IDLE_CTRL_BASE + off)], ctrl);
        }
    }

    #[test]
    fn scale_maxwell_fb_util_matches_stock_clock_ratio() {
        // Tesla M10 P0 (xbar = 1058 MHz, mclk = 2600 MHz): factor = 5 * xbar / mclk (~2.035).
        assert_eq!(
            scale_maxwell_fb_util(74_000, 1_000_000, 1_058_000, 2_600_000),
            15
        );
        assert_eq!(
            scale_maxwell_fb_util(110_000, 1_000_000, 1_058_000, 2_600_000),
            22
        );
        assert_eq!(
            scale_maxwell_fb_util(183_000, 1_000_000, 1_058_000, 2_600_000),
            37
        );
        assert_eq!(
            scale_maxwell_fb_util(405_000, 1_000_000, 1_058_000, 2_600_000),
            82
        );
        assert_eq!(
            scale_maxwell_fb_util(550_000, 1_000_000, 1_058_000, 2_600_000),
            100
        );

        // Quadro K2200 P0 (xbar = 1037.812 MHz, mclk = 2505 MHz).
        assert_eq!(
            scale_maxwell_fb_util(200_000, 1_000_000, 1_037_812, 2_505_000),
            41
        );
        assert_eq!(
            scale_maxwell_fb_util(500_000, 1_000_000, 1_037_812, 2_505_000),
            100
        );

        // Missing clock falls back to raw unscaled percentage; zero window returns 0.
        assert_eq!(scale_maxwell_fb_util(250_000, 1_000_000, 0, 2_600_000), 25);
        assert_eq!(scale_maxwell_fb_util(250_000, 1_000_000, 1_058_000, 0), 25);
        assert_eq!(scale_maxwell_fb_util(250_000, 0, 1_058_000, 2_600_000), 0);

        // Small window and extreme u32 values stay bounded and never panic.
        assert_eq!(scale_maxwell_fb_util(30, 150, 1_058_000, 2_600_000), 40);
        assert_eq!(
            scale_maxwell_fb_util(u32::MAX, u32::MAX, u32::MAX, u32::MAX),
            100
        );
    }

    #[test]
    fn init_marks_reset_pending_when_counter_reset_is_dropped() {
        let mut regs = MockRegs::default();
        seed_maxwell_idle_regs(&mut regs.map, &MAXWELL_ORIG_IDLE);
        let dropped_addr = PMU_IDLE_COUNT_BASE + PMU_IDLE_STRIDE;
        regs.map.insert(dropped_addr, 0x1234);

        struct DropSingleReset {
            inner: MockRegs,
            drop_addr: u32,
        }
        impl RegisterIo for DropSingleReset {
            fn read32(&mut self, addr: u32) -> Result<u32, NvStatus> {
                self.inner.read32(addr)
            }
            fn write32(&mut self, addr: u32, val: u32) -> Result<(), NvStatus> {
                if addr == self.drop_addr && val == PMU_IDLE_COUNT_RESET {
                    return Ok(());
                }
                self.inner.write32(addr, val)
            }
        }

        let mut io = DropSingleReset {
            inner: regs,
            drop_addr: dropped_addr,
        };
        let init = init_maxwell_hw_idle_counters(&mut io);
        let MaxwellIdleInit::Active(mut saved) = init else {
            panic!("expected Active with reset_pending, got {init:?}");
        };
        assert!(saved.reset_pending());
        // Next sample sees reset_pending and returns KeepPrevious instead of stale counts.
        assert_eq!(
            sample_maxwell_hw_idle_counters(&mut io, &mut saved),
            MaxwellIdleSample::KeepPrevious
        );
    }
}
