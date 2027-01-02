//! GP100 (Tesla P100): the application clock limit (`nvidia-smi -ac 715,<MHz>`, `-rac`) on a
//! card that holds a clock plan (`gp100_clock_plan::ClockPlan`).
//!
//! What nvidia-smi sends, as stock 580.178.04 answered on a Tesla P100 PCIe 16 GB
//! (`10de:15f8`) [O]:
//! 1. `0x2080a0a4` (vpstates info, `nvml_ctrl::perf_vpstates_info_gp100`) and `0x2080a0a6`
//!    (vpstates control, `vpstates_control`): seven vpstates;
//! 2. `0x2080e0a6` (vpstates control, set; 34720 bytes): the control as read, with vpstate 0's
//!    GPC value (`APP_CLOCK_OFFSET`) replaced by the clock asked for, in MHz of the plan's
//!    doubled GPC clock: `-ac 715,1113` sends 2227, `-rac` sends 2379 (`DEFAULT_MHZ2`, the
//!    default applications clock nvidia-smi shows as 1189 MHz). The answer echoes the input;
//! 3. `0x2080e086` (3 bytes): byte 0 enables (`1`) or disables (`0`) the limit
//!    (`ENABLE_OFFSET`); the answer echoes the input;
//! 4. `0x2080901a` (`frequency_list`): the 150 GPC frequencies (`FREQUENCIES`), MHz of the
//!    doubled clock, the same list for `nvidia-smi -q -d SUPPORTED_CLOCKS` (SD-158).
//!
//! The `FREQUENCIES` list is the recorded stock control list; a caller gates it to the recorded
//! board (`10de:15f8`) until the other GP100 boards are measured. No per-card clock ladder or
//! voltage is stored here: the rungs come from the card's own VBIOS clock plan
//! (`gp100_clock_plan::ClockPlan::point_khz`), and a rung is one of its four-clock points.
//!
//! The limit is a plan rung (`limit_rung`): the highest rung at or below the plan's held rung
//! whose GPC clock (kHz, doubled) is at or below the limit; rung 0 below the lowest. Nothing
//! here reads or writes a register or asks for a voltage: the kernel's hold tick does the move
//! through the plan's own checked moves (`gp100_operating_point::move_to`).

use super::gp100_clock_plan::CLOCKS;
use super::gp100_operating_point::{Error, Stopped};

/// The default applications clock in MHz of the doubled GPC clock (1189.5 MHz shown as 1189).
pub const DEFAULT_MHZ2: u16 = 2379;

/// Vpstates control (`0x2080a0a6` / `0x2080e0a6`): header bytes, entry stride, entry count.
pub const CONTROL_HEADER: usize = 0x28;
pub const CONTROL_STRIDE: usize = 0x88;
/// Vpstates info (`0x2080a0a4`): header bytes, entry stride.
pub const INFO_HEADER: usize = 0x4c;
pub const INFO_STRIDE: usize = 0x108;
/// Vpstates the card has (mask 0x7f).
pub const VPSTATES: usize = 7;
/// Clock slots per vpstate with a value on these cards.
pub const SLOTS: usize = 6;
/// Byte offset of slot 0's first value inside an entry (both layouts); a slot is 4 bytes in the
/// control (two u16) and 8 bytes in the info (four u16).
pub const SLOT_BASE: usize = 6;
/// The vpstate 0 GPC value nvidia-smi rewrites (control, absolute offset).
pub const APP_CLOCK_OFFSET: usize = CONTROL_HEADER + SLOT_BASE;
/// `0x2080e086` byte 0: 1 while the limit is in force.
pub const ENABLE_OFFSET: usize = 0;
/// Sizes of the controls (the RM method table's parameter sizes).
pub const CONTROL_BYTES: usize = 34720;
pub const INFO_BYTES: usize = 67396;
pub const ENABLE_BYTES: usize = 3;
pub const FREQUENCY_BYTES: usize = 2052;

/// Header word 0 of info and control, and the vpstate mask at byte 4.
pub const VERSION: u32 = 3;
/// The control's input word that asks for the default (1), and word 0 of that answer.
pub const DEFAULT_FLAG_OFFSET: usize = 0x24;
pub const DEFAULT_VERSION: u32 = 0xff;
pub const MASK: u32 = 0x7f;

/// `0x2080901a`: the GPC frequencies (MHz of the doubled clock) nvidia-smi offers, recorded on
/// the Tesla P100 PCIe 16 GB (`10de:15f8`, SD-158). These are the 2x NAFLL steps
/// `ndiv * 405 / 16` cut to whole MHz, from `ndiv` 2 (50) to the stock top 3822.
#[rustfmt::skip]
pub const FREQUENCIES: [u16; 150] = [
    50, 75, 101, 126, 151, 177, 202, 227, 253, 278, 303, 329, 354, 379, 405, 430, 455, 480, 506,
    531, 556, 582, 607, 632, 658, 683, 708, 734, 759, 784, 810, 835, 860, 885, 911, 936, 961, 987,
    1012, 1037, 1063, 1088, 1113, 1139, 1164, 1189, 1215, 1240, 1265, 1290, 1316, 1341, 1366,
    1392, 1417, 1442, 1468, 1493, 1518, 1544, 1569, 1594, 1620, 1645, 1670, 1695, 1721, 1746,
    1771, 1797, 1822, 1847, 1873, 1898, 1923, 1949, 1974, 1999, 2025, 2050, 2075, 2100, 2126,
    2151, 2176, 2202, 2227, 2252, 2278, 2303, 2328, 2354, 2379, 2404, 2430, 2455, 2480, 2505,
    2531, 2556, 2581, 2607, 2632, 2657, 2683, 2708, 2733, 2759, 2784, 2809, 2835, 2860, 2885,
    2910, 2936, 2961, 2986, 3012, 3037, 3062, 3088, 3113, 3138, 3164, 3189, 3214, 3240, 3265,
    3290, 3315, 3341, 3366, 3391, 3417, 3442, 3467, 3493, 3518, 3543, 3569, 3594, 3619, 3645,
    3670, 3695, 3720, 3746, 3771, 3796, 3822,
];

/// The application clock state of one GPU, as the controls set it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppClock {
    /// The last vpstate 0 GPC value set (`0x2080e0a6`), MHz of the doubled clock.
    pub requested_mhz2: u16,
    /// `0x2080e086` byte 0.
    pub enabled: bool,
}

impl AppClock {
    pub const DEFAULT: Self = Self {
        requested_mhz2: DEFAULT_MHZ2,
        enabled: false,
    };

    /// The limit in force, kHz of the doubled GPC clock (None: none).
    pub const fn limit_khz(self) -> Option<u32> {
        if self.enabled {
            Some(self.requested_mhz2 as u32 * 1000)
        } else {
            None
        }
    }
}

impl Default for AppClock {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Why a set (`0x2080e0a6`) is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetRefused {
    /// Shorter than vpstate 0's control entry.
    Short,
    /// Vpstate 0 is not in the input's mask.
    NoVpstate0,
    /// Vpstate 0's GPC value is 0.
    Zero,
    /// Vpstate 0's GPC value is not in the frequency list (`FREQUENCIES`, `0x2080901a`), the
    /// only values nvidia-smi offers: refused, so that a value in the wrong unit never picks
    /// a rung.
    NotListed,
}

/// The GPC value (MHz of the doubled clock) a `0x2080e0a6` input asks for.
pub fn read_set(params: &[u8]) -> Result<u16, SetRefused> {
    if params.len() < CONTROL_HEADER + CONTROL_STRIDE {
        return Err(SetRefused::Short);
    }
    if params[4] & 1 == 0 {
        return Err(SetRefused::NoVpstate0);
    }
    let value = crate::le::idx::u16(params, APP_CLOCK_OFFSET);
    if value == 0 {
        return Err(SetRefused::Zero);
    }
    if !FREQUENCIES.contains(&value) {
        return Err(SetRefused::NotListed);
    }
    Ok(value)
}

/// `0x2080e086` byte 0 (None: the input is shorter than 3 bytes).
pub fn read_enable(params: &[u8]) -> Option<bool> {
    (params.len() >= ENABLE_BYTES).then(|| params[ENABLE_OFFSET] != 0)
}

/// The vpstates control (`0x2080a0a6`) into `out`: upstream's GP100 answer
/// (`nvml_ctrl::perf_vpstates_control_gp100`, the seven vpstates), with vpstate 0's GPC value
/// set to `requested_mhz2`. With `DEFAULT_FLAG_OFFSET` 1 in the input word, word 0 is
/// `DEFAULT_VERSION`, the flag is kept and the GPC value is `DEFAULT_MHZ2`. (Recorded only
/// with no limit set, when both are 2379: which value it carries after `-ac` is inferred.)
/// False when `out` is shorter than `CONTROL_BYTES`; `out` is then untouched.
pub fn vpstates_control(out: &mut [u8], requested_mhz2: u16) -> bool {
    let default = crate::le::get::u32(out, DEFAULT_FLAG_OFFSET) == Some(1);
    if crate::rmapi::nvml_ctrl::perf_vpstates_control_gp100(out) != crate::rmapi::status::OK {
        return false;
    }
    let requested_mhz2 = if default {
        DEFAULT_MHZ2
    } else {
        requested_mhz2
    };
    crate::le::idx::put_u16(out, APP_CLOCK_OFFSET, requested_mhz2);
    true
}

/// The frequency list (`0x2080901a`) into `out` (zeroed first): byte 2 the count, then one u32
/// per frequency. False when `out` is shorter than `FREQUENCY_BYTES`; `out` is then untouched.
pub fn frequency_list(out: &mut [u8]) -> bool {
    if out.len() < FREQUENCY_BYTES {
        return false;
    }
    crate::le::idx::zero(out);
    crate::le::idx::put_u16(out, 2, FREQUENCIES.len() as u16);
    for (index, &mhz2) in FREQUENCIES.iter().enumerate() {
        crate::le::idx::put_u32(out, 4 + 4 * index, u32::from(mhz2));
    }
    true
}

/// One rung of the card's clock ladder: the four clocks of a plan point in
/// [`CLOCKS`](gp100_clock_plan::CLOCKS) order (kHz, doubled), as
/// `gp100_clock_plan::ClockPlan::point_khz` returns them. Rungs ascend by GPC2CLK (index 0).
pub type Rung = [u32; CLOCKS.len()];

/// The rung to hold: with no limit, `ceiling` (the rung the plan holds without one); with a
/// limit (kHz of the doubled GPC clock), the highest rung at or below `ceiling` whose GPC clock
/// is at or below it, rung 0 when even rung 0 is above it. `ceiling` past the ladder's end is
/// taken as its last rung.
pub fn limit_rung(rungs: &[Rung], ceiling: usize, limit_khz: Option<u32>) -> usize {
    let ceiling = ceiling.min(rungs.len().saturating_sub(1));
    let Some(limit) = limit_khz else {
        return ceiling;
    };
    (0..=ceiling)
        .rev()
        .find(|&index| rungs.get(index).is_some_and(|rung| rung[0] <= limit))
        .unwrap_or(0)
}

/// The lowest GPC clock (kHz of the doubled clock) an application clock limit holds: 797 MHz
/// shown (1,594,000 kHz doubled), the lowest application clock limit the fan service sets [O].
/// A lower limit holds the floor rung (`floor_rung`); rung 0 stays reachable for the idle drop.
pub const LIMIT_FLOOR_KHZ: u32 = 1_594_000;

/// The floor rung: the highest rung at or below `LIMIT_FLOOR_KHZ` (rung 0 if none).
pub fn floor_rung(rungs: &[Rung]) -> usize {
    limit_rung(rungs, rungs.len().saturating_sub(1), Some(LIMIT_FLOOR_KHZ))
}

/// The rung a limit move aims at: `limit_rung` of the limit, at most `ceiling`; not below the
/// floor rung (`floor_rung`) unless `idle` (the idle drop to rung 0) or the ceiling itself is
/// lower.
pub fn target_rung(rungs: &[Rung], ceiling: usize, limit_khz: Option<u32>, idle: bool) -> usize {
    let to = limit_rung(rungs, ceiling, limit_khz);
    if idle {
        return to;
    }
    to.max(floor_rung(rungs)).min(ceiling)
}

/// The clock nvidia-smi shows for a rung's GPC clock (kHz of the doubled clock): half of it.
pub const fn shown_khz(doubled_khz: u32) -> u32 {
    doubled_khz / 2
}

/// What follows a limit move (`move_to` outcome), from its result and direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterLimitMove {
    /// Arrived: hold the rung moved to.
    Hold,
    /// Nothing was set: the rung held stays held, and the rung asked for is not tried again
    /// until the limit changes (`Blocked`).
    Stay,
    /// A move up was sent and failed (or its rails did not read back), or a move down failed
    /// before its voltage request: one checked move back to the rung held before; hold that
    /// rung when it arrives. A move down goes clocks first and stops at the arrival watch
    /// before its voltage request (`gp100_operating_point::move_to`), so the regulators are
    /// still at the rung held: the way back raises the clock at that voltage.
    Back,
    /// A move down that changed something and failed after the clock arrived: its voltage
    /// request was sent, the regulators may be anywhere between: the failure path (`release`).
    Release,
}

/// `AfterLimitMove` of a move from rung `from` to rung `to` whose `move_to` ended in `outcome`.
/// A `Stopped` with `changed` false sent no voltage or clock setting (`Stay`). A clock that did
/// not arrive (`Error::NotReached`) leaves the voltage where it was (`Back`). Any other changed
/// failure on a move up (`to > from`) goes `Back`; on a move down it conservatively goes to the
/// failure path (`Release`), because the voltage request may have been sent.
pub fn after_limit_move(from: usize, to: usize, outcome: Result<(), Stopped>) -> AfterLimitMove {
    let Err(stopped) = outcome else {
        return AfterLimitMove::Hold;
    };
    if !stopped.changed {
        return AfterLimitMove::Stay;
    }
    if matches!(stopped.error, Error::NotReached) || to > from {
        AfterLimitMove::Back
    } else {
        AfterLimitMove::Release
    }
}

/// The rung the card is taken to be at when the move back (`AfterLimitMove::Back`) from
/// `failed` to `before` failed, for the failure path: `failed` when nothing of the move back
/// was set, otherwise `before`.
pub fn rung_after_failed_back(before: usize, failed: usize, back: Result<(), Stopped>) -> usize {
    match back {
        Err(stopped) if !stopped.changed => failed,
        _ => before,
    }
}

/// How long a lowered ceiling (`UpFailures`) and a blocked rung (`Blocked`) last (ms): then
/// the rung is tried again. A failure that depends on temperature or load should not cost the
/// rung for the whole session; 10 minutes is long next to a load's warm-up and the governor's
/// own steps (`gp100_power_cap::UP_HOLD_BACK_S` 120 s), so a rung that keeps failing is tried
/// at most six times an hour, and `MAX_UP_FAILURES` in a row still stops the moves up for good.
pub const COOLDOWN_MS: u64 = 600_000;

/// A rung the limit asked for that is not tried again while the application clock limit is
/// the one in force when it failed or was refused, for `COOLDOWN_MS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blocked {
    /// The rung that failed or was refused.
    pub rung: usize,
    /// The application clock limit then (kHz of the doubled clock; None: none).
    pub limit: Option<u32>,
    /// When it failed or was refused (ms on the monotonic clock).
    pub at_ms: u64,
}

impl Blocked {
    /// `COOLDOWN_MS` passed since it was blocked: the rung may be tried again.
    pub fn expired(self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.at_ms) >= COOLDOWN_MS
    }

    /// Still in force with this application clock limit (any other limit lifts it).
    pub fn holds(self, limit: Option<u32>) -> bool {
        self.limit == limit
    }

    /// A move to `to` under `limit` is not made.
    pub fn blocks(self, to: usize, limit: Option<u32>) -> bool {
        self.holds(limit) && self.rung == to
    }
}

/// Failed moves up in one hold (each with a way back that arrived) after which the limit
/// moves stop going up until the application clock limit changes.
pub const MAX_UP_FAILURES: u32 = 3;

/// What a failed move up changed (`UpFailures::failed_up`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterUpFailure {
    /// Limit moves go to this rung at most from now on.
    Lowered(usize),
    /// `MAX_UP_FAILURES` reached, or the ceiling went below the floor rung: no move up (and no
    /// idle drop) until the limit changes.
    Stopped,
}

/// The failed moves up of one hold: a lowered ceiling for the limit moves, and a count. Both
/// last until the application clock limit changes to a different value (`follow`; the same
/// value sent again, idle and wake keep them); the ceiling also lifts `COOLDOWN_MS` after it
/// was last lowered (`expire`), the count does not: `MAX_UP_FAILURES` failed moves up with no
/// move up arriving between them stop the moves up until the limit changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpFailures {
    /// The application clock limit when they started.
    limit: Option<u32>,
    /// The highest rung a limit move may go to (`usize::MAX`: not lowered).
    ceiling: usize,
    /// Failed moves up since the last move up that arrived.
    failed: u32,
    /// The ceiling went below the floor rung (`floor_rung`): no move up either.
    floored: bool,
    /// When the ceiling was last lowered (ms on the monotonic clock).
    lowered_ms: u64,
}

impl UpFailures {
    pub const NONE: Self = Self {
        limit: None,
        ceiling: usize::MAX,
        failed: 0,
        floored: false,
        lowered_ms: 0,
    };

    /// Lifts everything when the application clock limit is not the one they started under.
    pub fn follow(&mut self, limit: Option<u32>) {
        if self.limit != limit {
            *self = Self::NONE;
            self.limit = limit;
        }
    }

    /// The plan's ceiling (`plan_ceiling`), lowered.
    pub fn ceiling(&self, plan_ceiling: usize) -> usize {
        plan_ceiling.min(self.ceiling)
    }

    /// No move up until the limit changes.
    pub fn stopped(&self) -> bool {
        self.failed >= MAX_UP_FAILURES || self.floored
    }

    /// Failed moves up since the last move up that arrived.
    pub fn failures(&self) -> u32 {
        self.failed
    }

    /// A move up arrived: the count starts again (the ceiling stays).
    pub fn arrived_up(&mut self) {
        self.failed = 0;
    }

    /// `COOLDOWN_MS` after the ceiling was last lowered, it lifts (the count stays): returns
    /// the ceiling that was lifted. Never once the moves up are stopped (`stopped`).
    pub fn expire(&mut self, now_ms: u64) -> Option<usize> {
        if self.ceiling == usize::MAX || self.stopped() {
            return None;
        }
        if now_ms.saturating_sub(self.lowered_ms) < COOLDOWN_MS {
            return None;
        }
        let lifted = self.ceiling;
        self.ceiling = usize::MAX;
        Some(lifted)
    }

    /// A move up to `failed` did not arrive and the way back to the rung held did, at `now_ms`.
    /// The ceiling is lowered to the rung below `failed` (`failed - 1`), never raised. A
    /// ceiling below `floor` stops the moves up too.
    pub fn failed_up(&mut self, floor: usize, failed: usize, now_ms: u64) -> AfterUpFailure {
        self.failed = self.failed.saturating_add(1);
        self.lowered_ms = now_ms;
        self.ceiling = self.ceiling.min(failed.saturating_sub(1));
        if self.ceiling < floor {
            self.floored = true;
        }
        if self.stopped() {
            AfterUpFailure::Stopped
        } else {
            AfterUpFailure::Lowered(self.ceiling)
        }
    }
}

#[cfg(test)]
#[path = "gp100_app_clock_tests.rs"]
mod tests;
