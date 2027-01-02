//! Clean-room Quadro K2200 (`GM107GL`, `10de:13ba` / `10de:1097`) dynamic fan
//! curve over Maxwell `PGC6_SCI_FAN` (`0x0010_eb10` / `0x0010_eb14`).
//!
//! Register layout and update sequence match 580.178.04 `_nv051328rm` /
//! `_nv051333rm`. Hardware is untouched on capture; the original raw duty is
//! restored cleanly on teardown.

use crate::gpu::hbm_clock::is_bus_error;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

pub const K2200_DEVICE_ID: u16 = 0x13ba;
pub const K2200_SUBSYSTEM_ID: u32 = 0x1097_10de;
pub const NV_PGC6_SCI_FAN_CFG0_MAXWELL: u32 = 0x0010_eb10;
pub const NV_PGC6_SCI_FAN_CFG1_MAXWELL: u32 = 0x0010_eb14;
pub const SCI_FAN_CFG0_ENABLE: u32 = 1 << 27;
pub const SCI_FAN_CFG1_UPDATE_BIT: u32 = 1 << 31;
const DUTY_PERIOD_MASK: u32 = 0x1fff;

const MIN_PERIOD: u32 = 100;
// stock divergence SD-2996: opt-in Quadro K2200 dynamic thermal fan curve thresholds,
// ramp bounds, hysteresis, and sensor-unavailable 100% failsafe have no stock 580.178.04 derivation.
const MIN_FAN_PCT: u8 = 30;
const MAX_FAN_PCT: u8 = 100;
const RAMP_START_C: i32 = 42;
const RAMP_HIGH_C: i32 = 72;
const HYSTERESIS_PCT: u8 = 4;

/// Saved Quadro K2200 `PGC6_SCI_FAN` baseline for exact teardown restoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedK2200Fan {
    pub orig_cfg0: u32,
    pub period: u32,
    pub orig_duty_raw: u32,
    pub inverted: bool,
    pub last_pct: u8,
    pub last_duty_raw: u32,
    pub hw_synced: bool,
}

fn raw_to_pct(raw_duty: u32, period: u32, inverted: bool) -> u8 {
    if period == 0 {
        return MIN_FAN_PCT;
    }
    let clamped = raw_duty.min(period);
    let logical = if inverted { period - clamped } else { clamped };
    (((u64::from(logical) * 100) + u64::from(period) / 2) / u64::from(period)).min(100) as u8
}

fn pct_to_raw(pct: u8, period: u32, inverted: bool) -> u32 {
    let clamped = u32::from(pct.clamp(MIN_FAN_PCT, MAX_FAN_PCT));
    let logical = (period * clamped + 50) / 100;
    if inverted {
        period.saturating_sub(logical)
    } else {
        logical.min(period)
    }
}

/// Captures the current K2200 `PGC6_SCI_FAN` baseline without writing hardware.
/// Returns `None` for non-K2200 boards, PRI faults, disabled fan, or bad period.
pub fn capture_k2200_fan<I: RegisterIo>(
    io: &mut I,
    device_id: u16,
    subsystem_id: u32,
    inverted: bool,
) -> Option<SavedK2200Fan> {
    if device_id != K2200_DEVICE_ID || subsystem_id != K2200_SUBSYSTEM_ID {
        return None;
    }
    let cfg0 = io.read32(NV_PGC6_SCI_FAN_CFG0_MAXWELL).ok()?;
    let cfg1 = io.read32(NV_PGC6_SCI_FAN_CFG1_MAXWELL).ok()?;
    if is_bus_error(cfg0) || is_bus_error(cfg1) {
        return None;
    }
    if (cfg0 & SCI_FAN_CFG0_ENABLE) == 0 {
        return None;
    }
    let period = cfg0 & DUTY_PERIOD_MASK;
    if !(MIN_PERIOD..=DUTY_PERIOD_MASK).contains(&period) {
        return None;
    }
    let orig_duty_raw = cfg1 & DUTY_PERIOD_MASK;
    let last_pct = raw_to_pct(orig_duty_raw, period, inverted);
    Some(SavedK2200Fan {
        orig_cfg0: cfg0,
        period,
        orig_duty_raw,
        inverted,
        last_pct,
        last_duty_raw: orig_duty_raw,
        hw_synced: true,
    })
}

/// Evaluates the K2200 thermal fan curve with step-down hysteresis:
/// - `<= 42 C` -> `30%`
/// - `42..72 C` -> linear `30..85%`
/// - `>= 72 C` -> `100%`
///
/// Ramps up immediately when `target > current_pct`; ramps down only when
/// `target + 4 <= current_pct`.
pub const fn k2200_target_fan_pct(temp_c: i32, current_pct: u8) -> u8 {
    let target = if temp_c <= RAMP_START_C {
        MIN_FAN_PCT
    } else if temp_c >= RAMP_HIGH_C {
        MAX_FAN_PCT
    } else {
        (MIN_FAN_PCT as u32
            + ((temp_c - RAMP_START_C) as u32 * 55) / (RAMP_HIGH_C - RAMP_START_C) as u32)
            as u8
    };
    if target > current_pct || target.saturating_add(HYSTERESIS_PCT) <= current_pct {
        target
    } else {
        current_pct
    }
}

/// Evaluates the K2200 fan target with a fail-safe `100%` target when the
/// sensor reading is unavailable (invalid word or above the 125 C cap).
pub const fn k2200_target_fan_pct_or_failsafe(temp_c: Option<i32>, current_pct: u8) -> u8 {
    match temp_c {
        Some(t) => k2200_target_fan_pct(t, current_pct),
        None => MAX_FAN_PCT,
    }
}

fn write_sci_fan_raw<I: RegisterIo>(
    io: &mut I,
    period: u32,
    raw_duty: u32,
) -> Result<(), NvStatus> {
    let cfg0 = io.read32(NV_PGC6_SCI_FAN_CFG0_MAXWELL)?;
    let cfg1 = io.read32(NV_PGC6_SCI_FAN_CFG1_MAXWELL)?;
    if is_bus_error(cfg0) || is_bus_error(cfg1) {
        return Err(NvStatus(0x0f));
    }
    if (cfg0 & SCI_FAN_CFG0_ENABLE) == 0 {
        return Err(NvStatus(0x40));
    }
    // `_nv051333rm`: clear any pending update trigger before programming a new duty.
    if (cfg1 & SCI_FAN_CFG1_UPDATE_BIT) != 0 {
        io.write32(
            NV_PGC6_SCI_FAN_CFG1_MAXWELL,
            cfg1 & !SCI_FAN_CFG1_UPDATE_BIT,
        )?;
    }
    let next_cfg0 = (cfg0 & !DUTY_PERIOD_MASK) | (period & DUTY_PERIOD_MASK);
    let next_cfg1 =
        (cfg1 & !DUTY_PERIOD_MASK) | (raw_duty & DUTY_PERIOD_MASK) | SCI_FAN_CFG1_UPDATE_BIT;
    io.write32(NV_PGC6_SCI_FAN_CFG0_MAXWELL, next_cfg0)?;
    io.write32(NV_PGC6_SCI_FAN_CFG1_MAXWELL, next_cfg1)
}

fn verify_sci_fan_readback<I: RegisterIo>(
    io: &mut I,
    want_period: u32,
    want_duty: u32,
) -> Result<(), NvStatus> {
    let rb_cfg0 = io.read32(NV_PGC6_SCI_FAN_CFG0_MAXWELL)?;
    let rb_cfg1 = io.read32(NV_PGC6_SCI_FAN_CFG1_MAXWELL)?;
    if is_bus_error(rb_cfg0)
        || is_bus_error(rb_cfg1)
        || (rb_cfg0 & SCI_FAN_CFG0_ENABLE) == 0
        || (rb_cfg0 & DUTY_PERIOD_MASK) != want_period
        || (rb_cfg1 & DUTY_PERIOD_MASK) != want_duty
    {
        return Err(NvStatus(0x0f));
    }
    Ok(())
}

/// Applies `pct` (clamped to `30..=100%`) using the `_nv051333rm` sequence and
/// verifies bit 27, the period, and the duty by readback before marking the
/// cached `last_pct` and `last_duty_raw` as synchronized with hardware. Skips
/// writing only when both the percentage and exact raw PWM duty match the
/// cached values, so a rounded 100% baseline (e.g. `995/1000`) never suppresses
/// a `100%` failsafe write. Invalidates `hw_synced` before writing so a later
/// failsafe target is always reprogrammed and verified after an uncertain write
/// outcome.
/// Returns `Ok(true)` if hardware was updated, `Ok(false)` if unchanged.
pub fn apply_k2200_fan_pct<I: RegisterIo>(
    io: &mut I,
    saved: &mut SavedK2200Fan,
    pct: u8,
) -> Result<bool, NvStatus> {
    let clamped = pct.clamp(MIN_FAN_PCT, MAX_FAN_PCT);
    let raw = pct_to_raw(clamped, saved.period, saved.inverted);
    let want_period = saved.period & DUTY_PERIOD_MASK;
    let want_duty = raw & DUTY_PERIOD_MASK;
    if saved.hw_synced && clamped == saved.last_pct && want_duty == saved.last_duty_raw {
        return Ok(false);
    }
    saved.hw_synced = false;
    write_sci_fan_raw(io, want_period, want_duty)?;
    verify_sci_fan_readback(io, want_period, want_duty)?;
    saved.last_pct = clamped;
    saved.last_duty_raw = want_duty;
    saved.hw_synced = true;
    Ok(true)
}

/// Restores the exact boot `orig_duty_raw` and the boot period from `orig_cfg0` via
/// `_nv051333rm`; other CFG0 bits keep their live value. Verifies bit 27, the period,
/// and the duty by readback (ignoring self-clearing update bit 31).
pub fn restore_k2200_fan<I: RegisterIo>(
    io: &mut I,
    saved: &mut SavedK2200Fan,
) -> Result<(), NvStatus> {
    saved.hw_synced = false;
    let want_period = saved.orig_cfg0 & DUTY_PERIOD_MASK;
    let want_duty = saved.orig_duty_raw & DUTY_PERIOD_MASK;
    write_sci_fan_raw(io, want_period, want_duty)?;
    verify_sci_fan_readback(io, want_period, want_duty)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockFan {
        cfg0: u32,
        cfg1: u32,
        writes: [(u32, u32); 8],
        write_count: usize,
    }

    impl MockFan {
        fn k2200() -> Self {
            Self {
                cfg0: 0x1a00_03e8,
                cfg1: 0x0000_012b,
                writes: [(0, 0); 8],
                write_count: 0,
            }
        }
    }

    impl RegisterIo for MockFan {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_PGC6_SCI_FAN_CFG0_MAXWELL => Ok(self.cfg0),
                NV_PGC6_SCI_FAN_CFG1_MAXWELL => Ok(self.cfg1),
                _ => Err(NvStatus::INVALID_ARGUMENT),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.write_count < self.writes.len() {
                self.writes[self.write_count] = (offset, value);
            }
            self.write_count += 1;
            match offset {
                NV_PGC6_SCI_FAN_CFG0_MAXWELL => {
                    self.cfg0 = value;
                    Ok(())
                }
                NV_PGC6_SCI_FAN_CFG1_MAXWELL => {
                    self.cfg1 = value;
                    Ok(())
                }
                _ => Err(NvStatus::INVALID_ARGUMENT),
            }
        }
    }

    #[test]
    fn rejects_wrong_board_disabled_and_pri_fault() {
        let mut io = MockFan::k2200();
        assert!(capture_k2200_fan(&mut io, 0x1380, K2200_SUBSYSTEM_ID, false).is_none());
        assert!(capture_k2200_fan(&mut io, K2200_DEVICE_ID, 0x3751_3842, false).is_none());
        assert_eq!(io.write_count, 0);

        io.cfg0 = 0x1200_03e8; // bit 27 clear
        assert!(capture_k2200_fan(&mut io, K2200_DEVICE_ID, K2200_SUBSYSTEM_ID, false).is_none());

        io.cfg0 = 0xbadf_5040;
        assert!(capture_k2200_fan(&mut io, K2200_DEVICE_ID, K2200_SUBSYSTEM_ID, false).is_none());
    }

    #[test]
    fn curve_points_and_hysteresis() {
        assert_eq!(k2200_target_fan_pct(34, 30), 30);
        assert_eq!(k2200_target_fan_pct(42, 30), 30);
        assert_eq!(k2200_target_fan_pct(57, 30), 57);
        assert_eq!(k2200_target_fan_pct(72, 30), 100);
        assert_eq!(k2200_target_fan_pct(85, 57), 100);
        // Step-down hysteresis holds until target + 4 <= current.
        assert_eq!(k2200_target_fan_pct(57, 60), 60);
        assert_eq!(k2200_target_fan_pct(57, 61), 57);
    }

    #[test]
    fn failsafe_ramps_to_full_speed_and_recovers_on_valid_temp() {
        assert_eq!(k2200_target_fan_pct_or_failsafe(None, 30), 100);
        assert_eq!(k2200_target_fan_pct_or_failsafe(None, 100), 100);
        assert_eq!(k2200_target_fan_pct_or_failsafe(Some(57), 100), 57);
        assert_eq!(k2200_target_fan_pct_or_failsafe(Some(57), 60), 60);
        assert_eq!(k2200_target_fan_pct_or_failsafe(Some(57), 61), 57);
    }

    #[test]
    fn active_high_apply_pending_clear_and_exact_restore() {
        let mut io = MockFan::k2200();
        let mut saved =
            capture_k2200_fan(&mut io, K2200_DEVICE_ID, K2200_SUBSYSTEM_ID, false).unwrap();
        assert_eq!(saved.period, 1000);
        assert_eq!(saved.orig_duty_raw, 0x12b);
        assert_eq!(saved.last_pct, 30);
        assert_eq!(io.write_count, 0);

        // Captured raw duty 299 (0x12b) rounds to 30%, while exact 30% is 300:
        // the first apply updates hardware to 300; a repeat is a no-op.
        assert_eq!(apply_k2200_fan_pct(&mut io, &mut saved, 30), Ok(true));
        assert_eq!(io.cfg1 & DUTY_PERIOD_MASK, 300);
        let after_exact = io.write_count;
        assert_eq!(apply_k2200_fan_pct(&mut io, &mut saved, 30), Ok(false));
        assert_eq!(io.write_count, after_exact);

        // Pending bit 31 must be cleared before writing cfg0/cfg1.
        io.write_count = 0;
        io.cfg1 = SCI_FAN_CFG1_UPDATE_BIT | 0x12b;
        assert_eq!(apply_k2200_fan_pct(&mut io, &mut saved, 60), Ok(true));
        assert_eq!(io.writes[0], (NV_PGC6_SCI_FAN_CFG1_MAXWELL, 0x0000_012b));
        assert_eq!(io.writes[1], (NV_PGC6_SCI_FAN_CFG0_MAXWELL, 0x1a00_03e8));
        assert_eq!(
            io.writes[2],
            (NV_PGC6_SCI_FAN_CFG1_MAXWELL, SCI_FAN_CFG1_UPDATE_BIT | 600)
        );

        io.write_count = 0;
        assert_eq!(restore_k2200_fan(&mut io, &mut saved), Ok(()));
        assert!(!saved.hw_synced);
        assert_eq!(io.cfg1 & DUTY_PERIOD_MASK, 0x12b);
    }

    #[test]
    fn active_low_inverts_duty_math() {
        let mut io = MockFan {
            cfg0: 0x1a00_03e8,
            cfg1: 700,
            writes: [(0, 0); 8],
            write_count: 0,
        };
        let mut saved =
            capture_k2200_fan(&mut io, K2200_DEVICE_ID, K2200_SUBSYSTEM_ID, true).unwrap();
        assert_eq!(saved.last_pct, 30);
        assert_eq!(apply_k2200_fan_pct(&mut io, &mut saved, 75), Ok(true));
        assert_eq!(io.cfg1 & DUTY_PERIOD_MASK, 250);
        assert_eq!(restore_k2200_fan(&mut io, &mut saved), Ok(()));
        assert!(!saved.hw_synced);
        assert_eq!(io.cfg1 & DUTY_PERIOD_MASK, 700);
    }

    struct StaleFan {
        cfg0: u32,
        cfg1: u32,
        read_cfg1_override: Option<u32>,
        writes: usize,
    }

    impl RegisterIo for StaleFan {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_PGC6_SCI_FAN_CFG0_MAXWELL => Ok(self.cfg0),
                NV_PGC6_SCI_FAN_CFG1_MAXWELL => Ok(self
                    .read_cfg1_override
                    .filter(|_| self.writes >= 2)
                    .unwrap_or(self.cfg1)),
                _ => Err(NvStatus::INVALID_ARGUMENT),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            match offset {
                NV_PGC6_SCI_FAN_CFG0_MAXWELL => {
                    self.cfg0 = value;
                    Ok(())
                }
                NV_PGC6_SCI_FAN_CFG1_MAXWELL => {
                    self.cfg1 = value;
                    Ok(())
                }
                _ => Err(NvStatus::INVALID_ARGUMENT),
            }
        }
    }

    #[test]
    fn restore_detects_readback_mismatch() {
        let mut saved = SavedK2200Fan {
            orig_cfg0: 0x1a00_03e8,
            period: 1000,
            orig_duty_raw: 0x12b,
            inverted: false,
            last_pct: 60,
            last_duty_raw: 600,
            hw_synced: true,
        };
        let mut stale = StaleFan {
            cfg0: 0x1a00_03e8,
            cfg1: 600,
            read_cfg1_override: Some(600),
            writes: 0,
        };
        assert!(restore_k2200_fan(&mut stale, &mut saved).is_err());

        let mut fault = StaleFan {
            cfg0: 0x1a00_03e8,
            cfg1: 600,
            read_cfg1_override: Some(0xbadf_5040),
            writes: 0,
        };
        assert!(restore_k2200_fan(&mut fault, &mut saved).is_err());
    }

    #[test]
    fn apply_does_not_cache_last_pct_on_readback_mismatch() {
        let mut saved = SavedK2200Fan {
            orig_cfg0: 0x1a00_03e8,
            period: 1000,
            orig_duty_raw: 0x12b,
            inverted: false,
            last_pct: 60,
            last_duty_raw: 600,
            hw_synced: true,
        };
        let mut stale = StaleFan {
            cfg0: 0x1a00_03e8,
            cfg1: 600,
            read_cfg1_override: Some(600),
            writes: 0,
        };
        assert_eq!(
            apply_k2200_fan_pct(&mut stale, &mut saved, 100),
            Err(NvStatus(0x0f))
        );
        assert_eq!(saved.last_pct, 60);
        assert!(!saved.hw_synced);

        stale.read_cfg1_override = None;
        assert_eq!(apply_k2200_fan_pct(&mut stale, &mut saved, 100), Ok(true));
        assert_eq!(saved.last_pct, 100);
        assert!(saved.hw_synced);
        assert_eq!(stale.cfg1 & DUTY_PERIOD_MASK, 1000);
    }

    #[test]
    fn failed_step_down_invalidates_cache_so_failsafe_retries() {
        let mut saved = SavedK2200Fan {
            orig_cfg0: 0x1a00_03e8,
            period: 1000,
            orig_duty_raw: 0x12b,
            inverted: false,
            last_pct: 100,
            last_duty_raw: 1000,
            hw_synced: true,
        };
        let mut stale = StaleFan {
            cfg0: 0x1a00_03e8,
            cfg1: 1000,
            read_cfg1_override: Some(0xbadf_5040),
            writes: 0,
        };
        assert_eq!(
            apply_k2200_fan_pct(&mut stale, &mut saved, 60),
            Err(NvStatus(0x0f))
        );
        assert_eq!(stale.cfg1 & DUTY_PERIOD_MASK, 600);
        assert_eq!(saved.last_pct, 100);
        assert!(!saved.hw_synced);

        stale.read_cfg1_override = None;
        assert_eq!(apply_k2200_fan_pct(&mut stale, &mut saved, 100), Ok(true));
        assert_eq!(stale.cfg1 & DUTY_PERIOD_MASK, 1000);
        assert_eq!(saved.last_pct, 100);
        assert_eq!(saved.last_duty_raw, 1000);
        assert!(saved.hw_synced);
        assert_eq!(apply_k2200_fan_pct(&mut stale, &mut saved, 100), Ok(false));
    }

    #[test]
    fn rounded_100_pct_baseline_does_not_suppress_exact_failsafe_write() {
        let mut io = MockFan {
            cfg0: 0x1a00_03e8,
            cfg1: 995,
            writes: [(0, 0); 8],
            write_count: 0,
        };
        let mut saved =
            capture_k2200_fan(&mut io, K2200_DEVICE_ID, K2200_SUBSYSTEM_ID, false).unwrap();
        assert_eq!(saved.last_pct, 100);
        assert_eq!(saved.last_duty_raw, 995);
        assert_eq!(apply_k2200_fan_pct(&mut io, &mut saved, 100), Ok(true));
        assert_eq!(io.cfg1 & DUTY_PERIOD_MASK, 1000);
        assert_eq!(saved.last_duty_raw, 1000);
        let writes_after_first = io.write_count;
        assert_eq!(apply_k2200_fan_pct(&mut io, &mut saved, 100), Ok(false));
        assert_eq!(io.write_count, writes_after_first);

        let mut inv_io = MockFan {
            cfg0: 0x1a00_03e8,
            cfg1: 5,
            writes: [(0, 0); 8],
            write_count: 0,
        };
        let mut inv_saved =
            capture_k2200_fan(&mut inv_io, K2200_DEVICE_ID, K2200_SUBSYSTEM_ID, true).unwrap();
        assert_eq!(inv_saved.last_pct, 100);
        assert_eq!(inv_saved.last_duty_raw, 5);
        assert_eq!(
            apply_k2200_fan_pct(&mut inv_io, &mut inv_saved, 100),
            Ok(true)
        );
        assert_eq!(inv_io.cfg1 & DUTY_PERIOD_MASK, 0);
        assert_eq!(inv_saved.last_duty_raw, 0);
        let inv_writes_after_first = inv_io.write_count;
        assert_eq!(
            apply_k2200_fan_pct(&mut inv_io, &mut inv_saved, 100),
            Ok(false)
        );
        assert_eq!(inv_io.write_count, inv_writes_after_first);
    }
}
