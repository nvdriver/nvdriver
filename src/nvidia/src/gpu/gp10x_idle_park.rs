//! GP102 Boost 3.0 idle-park state machine and GPU-activity decode.
//!
//! Stock idles a GPU with an open CUDA context at P8 (low core clock, 405 MHz memory,
//! stock P8 host divider and 650 mV rail). The GP102 Boost 3.0 runtime keeps P0 and the
//! boosted ladder as long as the CUDA Subdevice holds its PERF_BOOST reference, so a
//! resident model between requests stays at ~2088 MHz / 5508 MHz / ~117 W. The runtime
//! clock uses this state machine to park at the verified P8 baseline (then at the VBIOS
//! P8 minimum clocks with the stock divider/rail step when the V/F guard accepts it)
//! after `idle_pstate_delay_s` of no GPU activity, with or without a held boost owner,
//! and to wake back to the saved boosted point on the first activity sample.
//!
//! The activity sample comes from the BAR0 status words that
//! `rmapi_node::update_live_telemetry` already uses for GP102 hwmon utilization
//! (`NV_PGRAPH_STATUS` and bit 31 of `NV_PFIFO_ENGINE_STATUS`), gated by
//! `PMC_ENABLE` bit 12 and `NV_PGRAPH_CUR_CTX` bit 31, plus the indexed
//! `NV_PFIFO_ENGINE_STATUS` words of the other runnable engines so copy-only work
//! keeps the GPU out of the park.

/// Poll interval while parked, in milliseconds.
pub const IDLE_PARK_WAKE_POLL_MS: u32 = 20;

/// `NV_PGRAPH_STATUS`: bit 0 is STATE_BUSY; the other bits can be set on an idle
/// engine without a resident context.
pub const GRAPHICS_STATUS_REG: u32 = 0x0040_0700;
/// `NV_PFIFO_ENGINE_STATUS`: indexed engine status words, stride 8, with bit 31
/// the busy flag used by the GP102 telemetry fallback. Word 0 is the graphics
/// engine.
pub const ENGINE_STATUS_REG: u32 = 0x0000_2640;
pub const ENGINE_STATUS_STRIDE: u32 = 8;
/// Number of `NV_PFIFO_ENGINE_STATUS` words on GP10x (tags `0..15`).
pub const ENGINE_STATUS_COUNT: usize = 15;
pub const ENGINE_STATUS_BUSY: u32 = 0x8000_0000;
/// `NV_PMC_ENABLE`: bit 12 enables the graphics engine.
pub const PMC_ENABLE_REG: u32 = 0x0000_0200;
/// `NV_PGRAPH_CUR_CTX`: bit 31 is set while a graphics/compute context is resident.
pub const GRAPHICS_CURRENT_CONTEXT_REG: u32 = 0x0040_9b00;
pub const GRAPHICS_CONTEXT_RESIDENT: u32 = 0x8000_0000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdleParkMode {
    Active,
    Parked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdleParkAction {
    None,
    Park,
    Wake,
}

/// Decodes one GP102 activity sample from the engine, context and status words.
///
/// Mirrors `thermal_power::gr_fallback_busy` for the graphics engine: a disabled
/// graphics engine (`PMC_ENABLE` bit 12 clear) or no resident context is idle,
/// which is the state of a runtime with no open CUDA context; the GP102 reads
/// PRI-error words at `NV_PGRAPH_CUR_CTX` and `NV_PGRAPH_STATUS` in that state, so
/// the PMC gate is checked first and the GR gate stays in force when the GR status
/// word is uninitialized. `gr_engine_status` is the indexed
/// `NV_PFIFO_ENGINE_STATUS` word of the graphics engine and is not treated as an
/// aggregate; `other_engine_statuses` carries the other runnable engines' indexed
/// words (copy and video engines), which are checked in both gated-idle cases too.
/// An unreadable gate or status word that prevents deciding yields `None`: an
/// unknown sample must be treated as activity so an unreadable register can never
/// keep the GPU parked.
pub fn decode_register_activity(
    pmc_enable: Option<u32>,
    current_context: Option<u32>,
    gr_status: Option<u32>,
    gr_engine_status: Option<u32>,
    other_engine_statuses: impl IntoIterator<Item = Option<u32>>,
) -> Option<bool> {
    let pmc = pmc_enable.filter(|&value| !super::gr_golden::is_pri_error(value))?;
    let gr_gated_idle = pmc & (1 << 12) == 0
        || current_context
            .filter(|&value| !super::gr_golden::is_pri_error(value))
            .is_some_and(|ctx| ctx & GRAPHICS_CONTEXT_RESIDENT == 0);
    let gr_busy = if gr_gated_idle {
        false
    } else {
        let gr = gr_status.filter(|&value| !super::gr_golden::is_pri_error(value))?;
        let eng = gr_engine_status.filter(|&value| !super::gr_golden::is_pri_error(value))?;
        gr & 1 != 0 || (eng & ENGINE_STATUS_BUSY) != 0
    };
    let mut other_busy = false;
    for status in other_engine_statuses {
        let word = status.filter(|&value| !super::gr_golden::is_pri_error(value))?;
        other_busy |= word & ENGINE_STATUS_BUSY != 0;
    }
    Some(gr_busy || other_busy)
}

/// Parks after `delay_s` of quiet samples while the runtime is idle (with or without
/// a held boost owner); wakes on the first non-quiet sample. Times are monotonic
/// nanoseconds from the runtime tick.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IdleParkGovernor {
    mode: IdleParkMode,
    idle_ns: u64,
    last_sample_ns: u64,
    have_sample: bool,
    transitions: u32,
}

impl IdleParkGovernor {
    pub const fn new() -> Self {
        Self {
            mode: IdleParkMode::Active,
            idle_ns: 0,
            last_sample_ns: 0,
            have_sample: false,
            transitions: 0,
        }
    }

    pub const fn is_parked(&self) -> bool {
        matches!(self.mode, IdleParkMode::Parked)
    }

    pub const fn idle_ns(&self) -> u64 {
        self.idle_ns
    }

    pub const fn transitions(&self) -> u32 {
        self.transitions
    }

    pub const fn last_sample_ns(&self) -> Option<u64> {
        if self.have_sample {
            Some(self.last_sample_ns)
        } else {
            None
        }
    }

    /// Drops the idle accumulator without changing the current mode.
    pub fn reset_idle(&mut self) {
        self.idle_ns = 0;
        self.have_sample = false;
    }

    /// Returns to `Active` at the baseline and forgets the idle window.
    pub fn reset(&mut self) {
        self.mode = IdleParkMode::Active;
        self.idle_ns = 0;
        self.have_sample = false;
    }

    /// A park transition could not be applied: return to `Active` and require
    /// a full idle window before trying to park again.
    pub fn abort_transition(&mut self) {
        if self.mode == IdleParkMode::Parked {
            self.mode = IdleParkMode::Active;
        }
        self.idle_ns = 0;
        self.have_sample = false;
    }

    /// A wake attempt failed while the hardware may still be parked: keep the
    /// parked state so the next active sample retries the wake. Unlike a failed
    /// park, this must not publish `Active` before the GPU actually woke.
    pub fn retain_parked_after_failed_wake(&mut self) {
        self.mode = IdleParkMode::Parked;
        self.idle_ns = 0;
        self.have_sample = false;
    }

    /// Advances the governor by one tick.
    ///
    /// `enabled` mirrors `idle_pstate`; `active` is the combined activity sample
    /// (true means a GPU is busy or the sample was unknown). Returns `Park` once the
    /// idle window has elapsed and `Wake` on the first active sample after parking,
    /// so a parked GPU leaves the low-power state without waiting another window.
    pub fn tick(
        &mut self,
        now_ns: u64,
        enabled: bool,
        delay_s: u32,
        active: bool,
    ) -> IdleParkAction {
        if !enabled {
            let was_parked = self.mode == IdleParkMode::Parked;
            self.mode = IdleParkMode::Active;
            self.idle_ns = 0;
            // No activity was sampled while disabled, so the first enabled tick
            // must not count the disabled time as idle.
            self.have_sample = false;
            return if was_parked {
                self.transitions = self.transitions.saturating_add(1);
                IdleParkAction::Wake
            } else {
                IdleParkAction::None
            };
        }
        match self.mode {
            IdleParkMode::Parked => {
                self.last_sample_ns = now_ns;
                self.have_sample = true;
                if active {
                    self.mode = IdleParkMode::Active;
                    self.idle_ns = 0;
                    self.transitions = self.transitions.saturating_add(1);
                    IdleParkAction::Wake
                } else {
                    IdleParkAction::None
                }
            }
            IdleParkMode::Active => {
                let elapsed = if self.have_sample {
                    now_ns.wrapping_sub(self.last_sample_ns)
                } else {
                    0
                };
                self.last_sample_ns = now_ns;
                self.have_sample = true;
                if active {
                    self.idle_ns = 0;
                    return IdleParkAction::None;
                }
                self.idle_ns = self.idle_ns.saturating_add(elapsed);
                // `delay_s == 0` behaves as one second, matching the GV100
                // `IdlePstateGovernor` threshold.
                let delay_ns = u64::from(delay_s.max(1)).saturating_mul(1_000_000_000);
                if self.idle_ns >= delay_ns {
                    self.mode = IdleParkMode::Parked;
                    self.idle_ns = 0;
                    self.transitions = self.transitions.saturating_add(1);
                    IdleParkAction::Park
                } else {
                    IdleParkAction::None
                }
            }
        }
    }
}

impl Default for IdleParkGovernor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK_NS: u64 = 200_000_000;

    #[test]
    fn register_activity_distinguishes_idle_busy_and_unreadable_words() {
        const PMC_ON: u32 = 0xdc2d_f1e1;
        const CTX_ON: u32 = 0x8000_1234;
        let idle_others = core::iter::empty();
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON),
                Some(CTX_ON),
                Some(0),
                Some(0),
                idle_others.clone()
            ),
            Some(false)
        );
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON),
                Some(CTX_ON),
                Some(1),
                Some(0),
                idle_others.clone()
            ),
            Some(true)
        );
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON),
                Some(CTX_ON),
                Some(0),
                Some(ENGINE_STATUS_BUSY),
                idle_others.clone()
            ),
            Some(true)
        );
        // Physical idle with no resident context: NV_PGRAPH_STATUS carries 0x81
        // and the GR engine's status bit 31 is stale, but the GPU is idle.
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON),
                Some(0),
                Some(0x0040_0081),
                Some(ENGINE_STATUS_BUSY),
                idle_others.clone()
            ),
            Some(false)
        );
        // GR disabled in PMC_ENABLE is idle when no other engine is busy; the GR
        // status word may be PRI-error/uninitialized and is still gated out.
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON & !(1 << 12)),
                Some(CTX_ON),
                None,
                None,
                idle_others.clone()
            ),
            Some(false)
        );
        // A copy engine busy keeps the GPU active even while the disabled GR gate
        // or the missing graphics context would otherwise call it idle.
        for (pmc, ctx) in [(PMC_ON & !(1 << 12), Some(CTX_ON)), (PMC_ON, Some(0))] {
            assert_eq!(
                decode_register_activity(
                    Some(pmc),
                    ctx,
                    None,
                    Some(ENGINE_STATUS_BUSY),
                    [Some(0), Some(ENGINE_STATUS_BUSY)].into_iter()
                ),
                Some(true)
            );
        }
        // GP102 with no open CUDA context: GR disabled in PMC_ENABLE and the
        // PGRAPH context/status words read PRI-error words (observed live).
        assert_eq!(
            decode_register_activity(
                Some(0x4000_e121),
                Some(0xbadf_5546),
                Some(0xbadf_1201),
                Some(0x1000_1000),
                idle_others.clone()
            ),
            Some(false)
        );
        assert_eq!(
            decode_register_activity(None, Some(CTX_ON), Some(0), Some(0), idle_others.clone()),
            None
        );
        // An unreadable context word with a readable idle status pair is idle;
        // a busy status bit still wins.
        assert_eq!(
            decode_register_activity(Some(PMC_ON), None, Some(0), Some(0), idle_others.clone()),
            Some(false)
        );
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON),
                Some(0xbadf_5546),
                Some(1),
                Some(0),
                idle_others.clone()
            ),
            Some(true)
        );
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON),
                Some(CTX_ON),
                None,
                Some(0),
                idle_others.clone()
            ),
            None
        );
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON),
                Some(CTX_ON),
                Some(0),
                None,
                idle_others.clone()
            ),
            None
        );
        assert_eq!(
            decode_register_activity(
                Some(0xbad0_0001),
                Some(CTX_ON),
                Some(0),
                Some(0),
                idle_others.clone()
            ),
            None
        );
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON),
                Some(CTX_ON),
                Some(0),
                Some(u32::MAX),
                idle_others
            ),
            None
        );
        // An unreadable other-engine word is unknown activity, not idle.
        assert_eq!(
            decode_register_activity(
                Some(PMC_ON & !(1 << 12)),
                Some(CTX_ON),
                None,
                None,
                [Some(0), None].into_iter()
            ),
            None
        );
    }

    #[test]
    fn parks_after_the_idle_window_and_wakes_on_the_first_active_sample() {
        let mut gov = IdleParkGovernor::new();
        let mut now = 1_000_000_000u64;
        // Prime the interval clock (no elapsed time yet), then 5 s of 200 ms quiet
        // samples: 24 more quiet ticks are not enough, the 25th parks.
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        for _ in 0..24 {
            now += TICK_NS;
            assert_eq!(
                gov.tick(now, true, 5, false),
                IdleParkAction::None,
                "idle={} ns",
                gov.idle_ns()
            );
            assert!(!gov.is_parked());
        }
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::Park);
        assert!(gov.is_parked());
        assert_eq!(gov.transitions(), 1);

        // Parked quiet ticks keep the parked state without another transition.
        now += IDLE_PARK_WAKE_POLL_MS as u64 * 1_000_000;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        assert!(gov.is_parked());

        // The first active sample wakes immediately: no extra delay or sample needed.
        now += IDLE_PARK_WAKE_POLL_MS as u64 * 1_000_000;
        assert_eq!(gov.tick(now, true, 5, true), IdleParkAction::Wake);
        assert!(!gov.is_parked());
        assert_eq!(gov.transitions(), 2);

        // After waking, the next active sample is already Active.
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 5, true), IdleParkAction::None);
    }

    #[test]
    fn any_active_sample_restarts_the_idle_window() {
        let mut gov = IdleParkGovernor::new();
        let mut now = 0u64;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        for _ in 0..24 {
            now += TICK_NS;
            assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        }
        // A short burst resets the accumulated idle time even if it was 4.8 s.
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 5, true), IdleParkAction::None);
        assert_eq!(gov.idle_ns(), 0);
        for _ in 0..24 {
            now += TICK_NS;
            assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        }
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::Park);
    }

    #[test]
    fn zero_delay_uses_a_one_second_minimum_window() {
        let mut gov = IdleParkGovernor::new();
        let mut now = 0u64;
        assert_eq!(gov.tick(now, true, 0, false), IdleParkAction::None);
        for _ in 0..4 {
            now += TICK_NS;
            assert_eq!(gov.tick(now, true, 0, false), IdleParkAction::None);
        }
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 0, false), IdleParkAction::Park);
    }

    #[test]
    fn disabling_the_governor_wakes_a_parked_gpu_and_never_parks() {
        let mut gov = IdleParkGovernor::new();
        let mut now = 0u64;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        for _ in 0..24 {
            now += TICK_NS;
            assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        }
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::Park);
        assert!(gov.is_parked());
        assert_eq!(gov.transitions(), 1);
        now += IDLE_PARK_WAKE_POLL_MS as u64 * 1_000_000;
        assert_eq!(gov.tick(now, false, 5, false), IdleParkAction::Wake);
        assert!(!gov.is_parked());
        assert_eq!(gov.transitions(), 2);
        // Disabled while active: no transition and no idle accumulation.
        for _ in 0..40 {
            now += TICK_NS;
            assert_eq!(gov.tick(now, false, 5, false), IdleParkAction::None);
        }
        assert!(!gov.is_parked());
        assert_eq!(gov.idle_ns(), 0);
        assert_eq!(gov.transitions(), 2);
    }

    #[test]
    fn disabled_time_is_not_counted_as_idle_after_re_enable() {
        let mut gov = IdleParkGovernor::new();
        let mut now = 0u64;
        assert_eq!(gov.tick(now, true, 5, true), IdleParkAction::None);
        // Disabled for 10 s while the GPU may be busy: no sample, no idle time.
        now += 10_000_000_000;
        assert_eq!(gov.tick(now, false, 5, true), IdleParkAction::None);
        assert_eq!(gov.last_sample_ns(), None);
        // The first enabled quiet tick only starts the window.
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        assert_eq!(gov.idle_ns(), 0);
        assert!(!gov.is_parked());
        for _ in 0..24 {
            now += TICK_NS;
            assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        }
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::Park);
    }

    #[test]
    fn failed_transition_requires_a_full_idle_window_again() {
        let mut gov = IdleParkGovernor::new();
        let mut now = 0u64;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        for _ in 0..24 {
            now += TICK_NS;
            assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        }
        now += TICK_NS;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::Park);
        // The hardware restore failed; the caller aborts the park.
        gov.abort_transition();
        assert!(!gov.is_parked());
        assert_eq!(gov.idle_ns(), 0);
        // The next quiet tick does not immediately retry the park.
        now += IDLE_PARK_WAKE_POLL_MS as u64 * 1_000_000;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        assert!(!gov.is_parked());
    }

    #[test]
    fn park_and_wake_cycle_repeats_without_latency_growth() {
        let mut gov = IdleParkGovernor::new();
        let mut now = 0u64;
        assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
        for cycle in 1..=3 {
            for _ in 0..24 {
                now += TICK_NS;
                assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::None);
            }
            now += TICK_NS;
            assert_eq!(gov.tick(now, true, 5, false), IdleParkAction::Park);
            assert_eq!(gov.transitions(), cycle * 2 - 1);
            now += IDLE_PARK_WAKE_POLL_MS as u64 * 1_000_000;
            assert_eq!(gov.tick(now, true, 5, true), IdleParkAction::Wake);
            assert_eq!(gov.transitions(), cycle * 2);
            now += TICK_NS;
            assert_eq!(gov.tick(now, true, 5, true), IdleParkAction::None);
        }
    }
}
