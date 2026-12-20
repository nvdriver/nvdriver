//! Fan 2.0 / 3.0 PWM Cooler & Acoustic Policy Controller (`OBJFAN` / `RmFan2XOverride`).
//!
//! Reads and programs NVIDIA hardware PWM fan duty cycle (`NV_THERM_PWM0` / `NV_THERM_PWM1`),
//! tachometer RPM (`NV_PMGR_TACH0`), zero-RPM fan-stop hysteresis, and linear thermal
//! fan curves for GeForce/Quadro/workstation cards and Linux `hwmon` (`pwm1`/`fan1_input`).

use crate::gpu::hbm_clock::is_bus_error;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_THERM_PWM0` shared/active thermal fan PWM period register (`0x200d8`;
/// verified in 580.178.04 `_nv059252rm` / `_nv059264rm`: `[12:0]` = period,
/// bit `24` = active/shared).
pub const NV_THERM_PWM0_SHARED: u32 = 0x0002_00d8;
/// `NV_THERM_PWM1` shared/active thermal fan PWM duty register (`0x200dc`;
/// verified in 580.178.04 `_nv059252rm`: `[12:0]` = duty high-time).
pub const NV_THERM_PWM1_SHARED: u32 = 0x0002_00dc;
/// Bit 24 of `NV_THERM_PWM0_SHARED`: shared/active PWM output enable (`_nv059264rm`).
pub const PWM0_SHARED_ACTIVE_BIT: u32 = 1 << 24;
const PWM_SHARED_MASK: u32 = 0x1fff;

/// Decodes live fan PWM duty cycle from `NV_THERM_PWM0_SHARED` (`0x200d8`) and
/// `NV_THERM_PWM1_SHARED` (`0x200dc`) as a `UFXP16_16` fraction in `0..=0x10000`
/// (matching `NV2080_CTRL_FAN_COOLER_STATUS_ACTIVE_PWM` `levelCurrent`/`levelTarget`).
///
/// Returns `None` on PRI errors, when `PWM0` bit 24 is clear (e.g., headless
/// passively cooled boards), or when the period field is zero.
pub fn read_live_pwm_fxp16(pwm0: u32, pwm1: u32) -> Option<u32> {
    if is_bus_error(pwm0) || is_bus_error(pwm1) {
        return None;
    }
    if (pwm0 & PWM0_SHARED_ACTIVE_BIT) == 0 {
        return None;
    }
    let period = pwm0 & PWM_SHARED_MASK;
    if period == 0 {
        return None;
    }
    let duty = (pwm1 & PWM_SHARED_MASK).min(period);
    let fxp = ((u64::from(duty) << 16) + u64::from(period) / 2) / u64::from(period);
    Some((fxp as u32).min(0x1_0000))
}

/// `NV_THERM_PWM0` (PWM period in clock ticks).
pub const NV_THERM_PWM0: u32 = 0x0002_00e0;
/// `NV_THERM_PWM1` (PWM high-time duty cycle; bit 31 = trigger/setting_new).
pub const NV_THERM_PWM1: u32 = 0x0002_00e4;
/// `NV_PMGR_TACH0` (fan tachometer pulse period register).
pub const NV_PMGR_TACH0: u32 = 0x0000_e728;

pub const PWM1_SETTING_NEW_BIT: u32 = 1 << 31;

/// Fan operating policy mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanMode {
    AutoCurve,
    ManualPercent(u8),
}

/// Fan 2.0 / 3.0 cooler & acoustic curve state (`RmFan2XOverride`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanCoolerState {
    pub mode: FanMode,
    pub zero_rpm_stop_temp_c: u8,
    pub zero_rpm_start_temp_c: u8,
    pub max_temp_c: u8,
    pub min_duty_pct: u8,
    pub max_duty_pct: u8,
    pub current_duty_pct: u8,
    pub fan_running: bool,
}

impl Default for FanCoolerState {
    fn default() -> Self {
        Self::new()
    }
}

impl FanCoolerState {
    pub const fn new() -> Self {
        Self {
            mode: FanMode::AutoCurve,
            zero_rpm_stop_temp_c: 45,
            zero_rpm_start_temp_c: 55,
            max_temp_c: 83,
            min_duty_pct: 30,
            max_duty_pct: 100,
            current_duty_pct: 0,
            fan_running: false,
        }
    }

    /// Evaluates the acoustic/thermal fan curve with zero-RPM hysteresis for `temp_c`
    /// and returns the target duty cycle percentage (`0..=100`).
    pub fn evaluate_curve(&mut self, temp_c: u8) -> u8 {
        if let FanMode::ManualPercent(pct) = self.mode {
            let clamped = pct.min(100);
            self.current_duty_pct = clamped;
            self.fan_running = clamped > 0;
            return clamped;
        }
        if !self.fan_running {
            if temp_c < self.zero_rpm_start_temp_c {
                self.current_duty_pct = 0;
                return 0;
            }
            self.fan_running = true;
        } else if temp_c <= self.zero_rpm_stop_temp_c {
            self.fan_running = false;
            self.current_duty_pct = 0;
            return 0;
        }

        let max_duty = self.max_duty_pct.min(100);
        let min_duty = self.min_duty_pct.min(max_duty);
        if temp_c >= self.max_temp_c {
            self.current_duty_pct = max_duty;
            return max_duty;
        }
        let span_t = u32::from(self.max_temp_c.saturating_sub(self.zero_rpm_start_temp_c)).max(1);
        let delta_t = u32::from(temp_c.saturating_sub(self.zero_rpm_start_temp_c));
        let span_d = u32::from(max_duty.saturating_sub(min_duty));
        let duty =
            (u32::from(min_duty) + (delta_t * span_d) / span_t).min(u32::from(max_duty)) as u8;
        self.current_duty_pct = duty;
        duty
    }

    /// Programs hardware `NV_THERM_PWM1` duty cycle (`0..=100%`) relative to `NV_THERM_PWM0` period.
    pub fn apply_pwm_duty(
        &mut self,
        io: &mut impl RegisterIo,
        duty_pct: u8,
    ) -> Result<(), NvStatus> {
        let pct = duty_pct.min(100);
        let raw_pwm0 = io.read32(NV_THERM_PWM0)?;
        if raw_pwm0 == u32::MAX {
            return Err(NvStatus(0x0f)); // NV_ERR_GPU_IS_LOST
        }
        let period = raw_pwm0 & 0x7fff_ffff;
        let effective_period = if period == 0 { 1000 } else { period };
        let hi = ((u64::from(effective_period) * u64::from(pct)) / 100) as u32;
        io.write32(NV_THERM_PWM1, PWM1_SETTING_NEW_BIT | (hi & 0x7fff_ffff))?;
        self.current_duty_pct = pct;
        self.fan_running = pct > 0;
        Ok(())
    }

    /// Reads current fan tachometer RPM from `NV_PMGR_TACH0`.
    pub fn read_tach_rpm(&self, io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
        let raw = io.read32(NV_PMGR_TACH0)?;
        if raw == u32::MAX {
            return Err(NvStatus(0x0f)); // NV_ERR_GPU_IS_LOST
        }
        let period = raw & 0x00ff_ffff;
        if period == 0 {
            return Ok(0);
        }
        // Standard 2-pulses-per-rev tachometer @ 108 MHz reference: RPM = (60 * 108_000_000) / (2 * period).
        Ok((3_240_000_000u64 / u64::from(period)) as u32)
    }
}

/// `NV_PGC6_SCI_FAN_CFG0` (`0x0011_8f10`; verified in stock `580.178.04` `_nv051586rm` / `_nv051329rm`).
pub const NV_PGC6_SCI_FAN_CFG0: u32 = 0x0011_8f10;
/// Bit 27 of `NV_PGC6_SCI_FAN_CFG0`: SCI fan controller enabled (`_nv051586rm` `test $0x8000000`).
pub const SCI_FAN_CFG0_ENABLE: u32 = 1 << 27;
/// Volta DCB GPIO pin wired to `SCI_FAN` (`_nv051586rm` `cmp $0x10, %r14d`).
pub const SCI_FAN_GPIO_PIN: u8 = 16;
/// 24-bit period/duty mask for `PMGR_FAN` / `PMGR_PWM` (`_nv051635rm`).
pub const PMGR_PWM_VALUE_MASK: u32 = 0x00ff_ffff;

/// Validated cached `OBJGPIO` lookup inputs for `_nv051586rm` PWM source resolution.
///
/// Mirrors the two in-memory `OBJGPIO` lookups in stock `580.178.04` `_nv051586rm` without
/// substituting live BAR0 GPIO reads:
/// - `out_hw_enum`: cached `outHwEnum` returned by `_nv029905rm` (populated on DCB 4.1 from
///   `word0[23:16]` via `_nv059910rm -> _nv029906rm`; callers must pass validated cached selector
///   evidence rather than inferring from DCB field names or substituting live GPIO registers).
/// - `pin_enables`: `Some((off_enable, on_enable))` when `_nv030029rm` succeeded for `pin`, or
///   `None` when the enable lookup failed (missing or invalid entry). Keeping lookup success
///   separate from `SCI_FAN` eligibility preserves `_nv051586rm`'s exact `NV_PGC6_SCI_FAN_CFG0`
///   read condition (`out_hw_enum == 0` and enable lookup succeeded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedGpioPwmInput {
    pub pin: u8,
    pub out_hw_enum: u8,
    pub pin_enables: Option<(u8, u8)>,
}

/// Hardware fan PWM generator block (`RM_PMU_PMGR_PWM_SOURCE_*`, verified in stock `580.178.04`
/// `_nv051586rm`, `_nv051343rm`, `_nv051644rm`, and `_nv051645rm`).
///
/// VID voltage-regulator PWM sources (`outHwEnum` `0x5d` -> `4`, `0x57` -> `5`) are intentionally
/// excluded so fan code can never match voltage-regulator PWM hardware (`0x20340..0x2034c`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PwmSource {
    PmgrFan = 1,
    PmgrPwm = 2,
    ThermPwm = 3,
    /// Volta `SCI_FAN` (`0x0a`): GPIO pin 16 with cached `outHwEnum == 0`, `off_enable == 1`,
    /// `on_enable == 1`, and `NV_PGC6_SCI_FAN_CFG0[27]` set (`_nv051586rm`).
    SciFan = 10,
}

impl PwmSource {
    /// Maps a validated cached `OBJGPIO` `outHwEnum` selector to its fan PWM source
    /// (`_nv051586rm`), rejecting VID voltage-regulator PWM (`0x57`/`0x5d`) and unknown values.
    pub const fn from_out_hw_enum(out_hw_enum: u8) -> Option<Self> {
        match out_hw_enum {
            0x59 => Some(Self::PmgrFan),
            0x5c => Some(Self::PmgrPwm),
            0x5e => Some(Self::ThermPwm),
            _ => None,
        }
    }

    /// Whether a DCB GPIO entry satisfies `_nv051586rm`'s static Volta `SCI_FAN` precondition
    /// (`pin == 16 && off_enable == 1 && on_enable == 1`).
    pub const fn is_sci_fan_gpio_eligible(pin: u8, off_enable: u8, on_enable: u8) -> bool {
        pin == SCI_FAN_GPIO_PIN && off_enable == 1 && on_enable == 1
    }

    /// Resolves a cooler's fan PWM source from validated cached `OBJGPIO` lookup evidence
    /// matching stock `580.178.04` `_nv051586rm`:
    ///
    /// - Missing/failed `outHwEnum` lookup (`cached == None`) or out-of-range pin (`pin >= 64`)
    ///   performs zero BAR0 reads and returns `None`.
    /// - Non-zero cached `out_hw_enum` resolves via [`Self::from_out_hw_enum`] with zero BAR0
    ///   reads (excluding VID `0x57`/`0x5d` and unknown values without live GPIO substitution).
    /// - Zero cached `out_hw_enum` performs zero BAR0 reads when `pin_enables` is `None` (failed
    ///   `_nv030029rm` lookup). When `pin_enables` is `Some((off_enable, on_enable))`, reads
    ///   `NV_PGC6_SCI_FAN_CFG0` (`0x118f10`) once before checking `pin == 16`, `off_enable == 1`,
    ///   `on_enable == 1`, and bit 27 (`_nv051586rm` `96db88..96dbc8`), failing closed on I/O
    ///   errors or PRI faults (`is_bus_error`).
    pub fn resolve_from_cached_gpio(
        io: &mut impl RegisterIo,
        cached: Option<CachedGpioPwmInput>,
    ) -> Option<Self> {
        let input = cached?;
        if input.pin >= 64 {
            return None;
        }
        if input.out_hw_enum != 0 {
            return Self::from_out_hw_enum(input.out_hw_enum);
        }
        let (off_enable, on_enable) = input.pin_enables?;
        let sci0 = io.read32(NV_PGC6_SCI_FAN_CFG0).ok()?;
        if !Self::is_sci_fan_gpio_eligible(input.pin, off_enable, on_enable) {
            return None;
        }
        if is_bus_error(sci0) || (sci0 & SCI_FAN_CFG0_ENABLE) == 0 {
            return None;
        }
        Some(Self::SciFan)
    }

    pub const fn is_sci_fan(self) -> bool {
        matches!(self, Self::SciFan)
    }

    /// Raw period/duty bitmask for this PWM block (`_nv051343rm` / `_nv051635rm` / `_nv059254rm`).
    pub const fn value_mask(self) -> u32 {
        match self {
            Self::PmgrFan | Self::PmgrPwm => PMGR_PWM_VALUE_MASK,
            Self::ThermPwm | Self::SciFan => PWM_SHARED_MASK,
        }
    }

    /// Reference clock frequency in Hz (`_nv051343rm` 27 MHz for `SCI_FAN`; `_nv051644rm` /
    /// `_nv051645rm` 108 MHz for `THERM_PWM`, `PMGR_FAN`, and `PMGR_PWM`).
    pub const fn pmu_pwm_clk_hz(self) -> u32 {
        match self {
            Self::SciFan => 27_000_000,
            Self::ThermPwm | Self::PmgrFan | Self::PmgrPwm => 108_000_000,
        }
    }

    /// Whether hardware supports thermal `MAXFAN` override on this source (`ThermPwm` / `SciFan`).
    pub const fn supports_max_fan(self) -> bool {
        matches!(self, Self::ThermPwm | Self::SciFan)
    }

    /// Raw PMU period ticks (`clk_hz / freq_hz`, `_nv051645rm`), returning `None` if `freq_hz == 0`,
    /// the quotient is `0`, or it exceeds [`Self::value_mask`].
    pub const fn pmu_raw_period(self, freq_hz: u32) -> Option<u32> {
        if freq_hz == 0 {
            return None;
        }
        let raw = self.pmu_pwm_clk_hz() / freq_hz;
        if raw == 0 || raw > self.value_mask() {
            None
        } else {
            Some(raw)
        }
    }
}

/// `RM_PMU_UNIT_FAN` (`0x12`; verified in stock `580.178.04` `_nv013281rm` / `_nv027043rm` / `_nv027079rm`).
pub const PMU_UNIT_FAN: u8 = 0x12;
/// `RM_PMU_RPC_ID_FAN_LOAD` (`0x01`; verified in stock `580.178.04` `_nv013281rm`).
pub const PMU_FUNC_FAN_LOAD: u8 = 0x01;
/// Wire payload size (`0x14` bytes) of `RM_PMU_RPC_STRUCT_FAN_LOAD` (`_nv013281rm`).
pub const PMU_RPC_SIZE_FAN_LOAD: usize = 0x14;

/// Builds the 20-byte (`0x14`) `RM_PMU_UNIT_FAN` (`0x12`) `RM_PMU_RPC_ID_FAN_LOAD` (`0x01`)
/// RPC payload (`bLoad` at `+0x10`, verified in stock `580.178.04` `_nv013281rm`).
pub const fn build_pmu_fan_load_rpc(load: bool) -> [u8; PMU_RPC_SIZE_FAN_LOAD] {
    let mut rpc = [0u8; PMU_RPC_SIZE_FAN_LOAD];
    rpc[1] = PMU_UNIT_FAN;
    rpc[2] = PMU_FUNC_FAN_LOAD;
    rpc[0x10] = load as u8;
    rpc
}

/// Classification of a `RM_PMU_RPC_ID_FAN_LOAD` (`load` or `unload`) execution result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmuFanLoadReply {
    /// Doorbell was published on a healthy transport, the full 20-byte response was copied back
    /// into the caller's RPC buffer (`flags & 2 == 0`), and PMU firmware replied `NvStatus::OK`.
    AckOk,
    /// Refused before doorbell publication (no hardware store issued) or explicitly rejected by
    /// PMU firmware in a copied full response. Carries the non-success `NvStatus` code for
    /// diagnostics.
    Rejected(u32),
    /// Post-doorbell timeout, short/uncopied reply (`flags & 2 != 0`), transport failure, or
    /// post-publication I/O error: PMU fan ownership is ambiguous. Carries `0x8000_0000 | status`
    /// for diagnostics.
    Uncertain(u32),
}

/// Classifies a `pmu_fbq::Transport::execute` outcome for `RM_PMU_RPC_ID_FAN_LOAD`.
///
/// Accounts for `pmu_fbq` publication guarantees (`pmu_fbq.rs`), full-vs-short reply copying,
/// and firmware timeout replies:
/// - `execute_with_scratch` resets `last_execute_published` to `false` before validation, and
///   `Io::write32` returning `Err` guarantees no doorbell store was issued. Any failure with
///   `published == false` (whether `Ok(_)` or `Err(_)`) therefore never reached the PMU and
///   returns [`PmuFanLoadReply::Rejected`] so it cannot establish new PMU ownership while still
///   preserving the diagnostic status code.
/// - `pmu_fbq::Transport::copy_reply` only copies the PMU's response into the caller's RPC buffer
///   when message `flags & 2 == 0` (`reply_copied == true`); on short replies (`flags & 2 != 0`,
///   `reply_copied == false`), `copy_reply` reads 16 bytes into a private stack buffer and leaves
///   the caller's request untouched (so untouched `rpc[5] == 0` maps to `Ok(NvStatus::OK)` even
///   for non-zero firmware errors). Requiring affirmative `reply_copied == true` ensures every
///   published uncopied/short reply stays [`PmuFanLoadReply::Uncertain`] without relying on any
///   unproved firmware byte-4 convention.
/// - Both an unanswered published host wait timeout (`#1993` `cancel_published`, which leaves
///   `transport.has_failed() == false`) and explicit PMU firmware status bytes `0x04`/`0x13`
///   (`pmu_reply::firmware_status`) map to `NvStatus(0x65)` (`pmu_fbq::TIMEOUT`). Published
///   `0x65` stays conservatively [`PmuFanLoadReply::Uncertain`]: it cannot certify cooling,
///   release PMU fan ownership, or permit direct BAR0 overrides.
/// - `Ok(NvStatus::OK)` requires `published && !transport_failed && reply_copied` to return
///   [`PmuFanLoadReply::AckOk`].
pub const fn classify_pmu_fan_load_reply(
    exec_res: Result<NvStatus, NvStatus>,
    published: bool,
    transport_failed: bool,
    reply_copied: bool,
) -> PmuFanLoadReply {
    match exec_res {
        Ok(st) if st.0 == NvStatus::OK.0 && published && !transport_failed && reply_copied => {
            PmuFanLoadReply::AckOk
        }
        Ok(st)
            if published
                && (transport_failed
                    || st.0 == crate::gpu::pmu_fbq::TIMEOUT.0
                    || !reply_copied) =>
        {
            PmuFanLoadReply::Uncertain(0x8000_0000 | st.0)
        }
        Ok(st) => PmuFanLoadReply::Rejected(st.0),
        Err(st) if published => PmuFanLoadReply::Uncertain(0x8000_0000 | st.0),
        Err(st) => PmuFanLoadReply::Rejected(st.0),
    }
}

/// Transparent `pmu_fbq::Io` wrapper that records affirmative full-copy evidence for a single
/// `RM_PMU_RPC_ID_FAN_LOAD` execution without modifying shared `pmu_fbq::Transport` semantics.
///
/// Tracks the exact LPQ command element staged by `surface_write_command` and the doorbell store
/// to `LPQ_HEAD`, then marks `reply_copied = true` only when `surface_read` succeeds for that
/// slot's `REQUEST_OFFSET` with full length `PMU_RPC_SIZE_FAN_LOAD` (`0x14` bytes), distinguishing
/// the full caller-buffer copy (`flags & 2 == 0`) from the 16-byte (`0x10`) private-stack short
/// copy (`flags & 2 != 0`).
struct FanLoadReplyObserver<'a, S: crate::gpu::pmu_fbq::Io> {
    inner: &'a mut S,
    reply_source: Option<u32>,
    doorbell_written: bool,
    reply_copied: bool,
}

impl<'a, S: crate::gpu::pmu_fbq::Io> FanLoadReplyObserver<'a, S> {
    fn new(inner: &'a mut S) -> Self {
        Self {
            inner,
            reply_source: None,
            doorbell_written: false,
            reply_copied: false,
        }
    }
}

impl<S: crate::gpu::pmu_fbq::Io> crate::gpu::pmu_fbq::Io for FanLoadReplyObserver<'_, S> {
    type Timeout = S::Timeout;

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.inner.read32(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        let res = self.inner.write32(offset, value);
        if res.is_ok() && offset == crate::gpu::pmu_fbq::LPQ_HEAD && self.reply_source.is_some() {
            self.doorbell_written = true;
        }
        res
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        let res = self.inner.surface_read(offset, out);
        if res.is_ok()
            && self.doorbell_written
            && self.reply_source == Some(offset)
            && out.len() == PMU_RPC_SIZE_FAN_LOAD
        {
            self.reply_copied = true;
        }
        res
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.inner.surface_write(offset, bytes)
    }

    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; crate::gpu::pmu_fbq::REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let res = self.inner.surface_write_command(offset, header, request);
        if res.is_ok()
            && (crate::gpu::pmu_fbq::LPQ_OFFSET..crate::gpu::pmu_fbq::MSGQ_OFFSET).contains(&offset)
            && (offset - crate::gpu::pmu_fbq::LPQ_OFFSET)
                .is_multiple_of(crate::gpu::pmu_fbq::COMMAND_ELEMENT)
            && request.len() == PMU_RPC_SIZE_FAN_LOAD
        {
            self.reply_source = offset.checked_add(crate::gpu::pmu_fbq::REQUEST_OFFSET);
            self.doorbell_written = false;
            self.reply_copied = false;
        }
        res
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.inner.bus_flush()
    }

    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        self.inner.timeout_start()
    }

    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        line: u32,
    ) -> Result<NvStatus, NvStatus> {
        self.inner.timeout_check(timeout, line)
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        self.inner.interrupt_pass()
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.inner.init_done()
    }

    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.inner.gpu_section(begin)
    }

    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.inner.falcon_lookup(falcon)
    }

    fn event_time(&mut self) -> Result<u32, NvStatus> {
        self.inner.event_time()
    }

    fn event(
        &mut self,
        handler: Option<&'static crate::gpu::pmu_events::Handler>,
        message: &[u8; crate::gpu::pmu_fbq::MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        self.inner.event(handler, message)
    }

    fn state_dump(&mut self, kind: u32) -> Result<(), NvStatus> {
        self.inner.state_dump(kind)
    }

    fn halted(&mut self) -> Result<(), NvStatus> {
        self.inner.halted()
    }
}

/// Executes `RM_PMU_RPC_ID_FAN_LOAD(load)` (`_nv013281rm`) over `pmu_fbq::Transport` on LPQ and
/// classifies the reply using explicit full-copy evidence (`flags & 2 == 0`).
///
/// Preserves shared `pmu_fbq::Transport` semantics unchanged while guaranteeing that short
/// replies (`flags & 2 != 0`, which copy 16 bytes into a private stack buffer and leave the
/// caller's 20-byte RPC untouched) never produce [`PmuFanLoadReply::AckOk`] for either load or
/// unload.
fn execute_pmu_fan_load<S: crate::gpu::pmu_fbq::Io>(
    transport: &mut crate::gpu::pmu_fbq::Transport,
    io: &mut S,
    load: bool,
) -> PmuFanLoadReply {
    let mut rpc = build_pmu_fan_load_rpc(load);
    let mut obs = FanLoadReplyObserver::new(io);
    let exec_res = transport.execute(&mut obs, &mut rpc);
    classify_pmu_fan_load_reply(
        exec_res,
        transport.last_execute_published(),
        transport.has_failed(),
        obs.reply_copied,
    )
}

/// Verification state of the VBIOS `BIT 'P'` v2 Fan Cooler (`0x58`) and Fan Policy (`0x5c`)
/// tables prior to GV100 cooling classification (`_nv027163rm` / `_nv013029rm` / `_nv013030rm`).
///
/// Defaults to [`Self::MissingOrInvalid`] so absent, skipped, or failed VBIOS evidence can never
/// default to passive cooling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VbiosFanTableEvidence {
    /// VBIOS capture was skipped or failed, `BIT 'P'` v2 was absent or corrupt, or either fan
    /// table pointer/header/slice failed structural validation. Always classifies as
    /// [`VbiosCoolingConfig::Unknown`].
    #[default]
    MissingOrInvalid,
    /// A complete VBIOS image with a valid `BIT 'P'` v2 token was parsed and both fan table
    /// slots (`0x58` and `0x5c`) passed structural validation (each slot is either explicitly
    /// absent/zero or points to a well-formed v1.x table within bounds).
    Verified,
}

/// Summary of decoded VBIOS `BIT 'P'` Fan Cooler (`0x58`) and Fan Policy (`0x5c`) tables plus
/// resolved Volta `SCI_FAN` status (`_nv027163rm` / `_nv013029rm` / `_nv013030rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct VbiosFanTableSummary {
    /// Must be [`VbiosFanTableEvidence::Verified`] before any passive or active classification
    /// is accepted. Defaults to [`VbiosFanTableEvidence::MissingOrInvalid`].
    pub evidence: VbiosFanTableEvidence,
    /// Bitmask in cooler index space of active Fan Cooler entries (`ACTIVE_PWM` /
    /// `ACTIVE_PWM_TACH_CORR`) in table `0x58`.
    pub active_cooler_mask: u32,
    /// `true` if any non-zero unrecognized cooler entry type appeared in table `0x58`.
    pub unrecognized_cooler_present: bool,
    /// Bitmask in policy slot space of active Fan Policy entries in table `0x5c`.
    pub active_policy_mask: u32,
    /// Bitmask in cooler index space of cooler indices targeted by the active Fan Policy
    /// entries in `active_policy_mask`.
    pub policy_target_cooler_mask: u32,
    /// `true` if any non-zero unrecognized or orphaned policy entry appeared in table `0x5c`.
    pub unrecognized_policy_present: bool,
    /// Bitmask in cooler index space of active coolers whose PWM source resolved to
    /// [`PwmSource::SciFan`].
    pub active_sci_fan_cooler_mask: u32,
}

/// VBIOS cooling classification derived from [`VbiosFanTableSummary`].
///
/// Defaults to [`Self::Unknown`]: missing, skipped, malformed, unrecognized, or mismatched
/// cooler/policy tables never authorize passive cooling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VbiosCoolingConfig {
    /// Uncaptured, malformed, unrecognized, or mismatched VBIOS fan tables (fail-closed).
    #[default]
    Unknown,
    /// Well-formed VBIOS explicitly declaring zero active coolers and zero active policies.
    ConfirmedPassive,
    /// Well-formed VBIOS with both active coolers and active policies; `sci_fan` is `true` only
    /// when at least one active cooler resolved to Level-2 PMU-owned [`PwmSource::SciFan`] and is
    /// targeted by an active Fan Policy.
    Active { sci_fan: bool },
}

impl VbiosCoolingConfig {
    /// Derives [`VbiosCoolingConfig`] fail-closed from a decoded VBIOS fan table summary.
    ///
    /// Policy slots (`active_policy_mask`) and cooler indices (`active_cooler_mask`,
    /// `policy_target_cooler_mask`, `active_sci_fan_cooler_mask`) are kept distinct: `Active {
    /// sci_fan: true }` requires verified tables with consistent cooler-space target masks and at
    /// least one active [`PwmSource::SciFan`] cooler directly covered by an active policy.
    pub const fn from_summary(summary: VbiosFanTableSummary) -> Self {
        if !matches!(summary.evidence, VbiosFanTableEvidence::Verified)
            || summary.unrecognized_cooler_present
            || summary.unrecognized_policy_present
            || (summary.policy_target_cooler_mask & !summary.active_cooler_mask) != 0
            || (summary.active_sci_fan_cooler_mask & !summary.active_cooler_mask) != 0
            || (summary.active_policy_mask != 0) != (summary.policy_target_cooler_mask != 0)
            || summary.policy_target_cooler_mask.count_ones()
                > summary.active_policy_mask.count_ones()
        {
            return Self::Unknown;
        }
        match (
            summary.active_cooler_mask != 0,
            summary.active_policy_mask != 0,
        ) {
            (false, false) => Self::ConfirmedPassive,
            (true, true) => Self::Active {
                sci_fan: (summary.active_cooler_mask
                    & summary.policy_target_cooler_mask
                    & summary.active_sci_fan_cooler_mask)
                    != 0,
            },
            _ => Self::Unknown,
        }
    }
}

/// Autonomous PMU `RM_PMU_UNIT_FAN` (`0x12`) load ownership tracked across a GV100 session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PmuFanOwnership {
    /// `FAN_LOAD(true)` has not been loaded or was cleanly unloaded via `FAN_LOAD(false)`.
    #[default]
    NotLoaded,
    /// `FAN_LOAD(true)` returned confirmed [`PmuFanLoadReply::AckOk`] for the current VBIOS
    /// classification.
    Loaded,
    /// `FAN_LOAD(true)` or `FAN_LOAD(false)` ended ambiguously, or the VBIOS classification
    /// changed while PMU ownership was held; cooling is not confirmed and teardown must still
    /// attempt `FAN_LOAD(false)`.
    LoadUncertain,
}

impl PmuFanOwnership {
    /// Whether PMU fan ownership is held or ambiguous (`Loaded` or `LoadUncertain`).
    ///
    /// While `true`, teardown must issue `FAN_LOAD(false)` (`_nv027074rm`) and direct BAR0 fan
    /// overrides must remain barred until `FAN_LOAD(false)` returns confirmed
    /// [`PmuFanLoadReply::AckOk`].
    pub const fn is_held(self) -> bool {
        matches!(self, Self::Loaded | Self::LoadUncertain)
    }
}

/// Stable identity of one GPU and one lifetime of its PMU queues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmuFanIdentity {
    pub gpu_id: u32,
    /// Must change on device replacement or PMU reinitialization, even if
    /// the GPU ID and queue storage are reused.
    pub generation: u64,
}

/// Device binding for FAN_LOAD. The per-call provider must verify that the
/// transport belongs to its own live PMU before returning the owner's identity.
/// Return `None` for a foreign transport or unverifiable binding. This lookup
/// must be side-effect free and the binding must remain stable through the call.
pub trait PmuFanIo: crate::gpu::pmu_fbq::Io {
    fn pmu_fan_identity(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
    ) -> Option<PmuFanIdentity>;
}

/// Private authoritative GV100 cooling state embedded on [`crate::gpu::pmu_fbq::Transport`].
///
/// Keyed by [`PmuFanIdentity`] so all [`Gv100CoolingSession`] handles bound to the same GPU and
/// PMU generation observe and mutate the same VBIOS classification and PMU fan ownership, while a
/// new generation starts fresh (`Unknown` / `NotLoaded`) without letting stale handles mutate it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TransportFanCooling {
    generation: u64,
    gpu_id: u32,
    bound: bool,
    vbios: VbiosCoolingConfig,
    ownership: PmuFanOwnership,
}

impl TransportFanCooling {
    pub(super) const fn new() -> Self {
        Self {
            generation: 0,
            gpu_id: 0,
            bound: false,
            vbios: VbiosCoolingConfig::Unknown,
            ownership: PmuFanOwnership::NotLoaded,
        }
    }

    const fn matches(&self, device: PmuFanIdentity) -> bool {
        self.bound && self.gpu_id == device.gpu_id && self.generation == device.generation
    }

    const fn snapshot_for(&self, device: PmuFanIdentity) -> (VbiosCoolingConfig, PmuFanOwnership) {
        if self.matches(device) {
            (self.vbios, self.ownership)
        } else {
            (VbiosCoolingConfig::Unknown, PmuFanOwnership::NotLoaded)
        }
    }

    fn bind_device(&mut self, device: PmuFanIdentity) -> &mut Self {
        if !self.matches(device) {
            self.gpu_id = device.gpu_id;
            self.generation = device.generation;
            self.bound = true;
            self.vbios = VbiosCoolingConfig::Unknown;
            self.ownership = PmuFanOwnership::NotLoaded;
        }
        self
    }

    fn set_vbios(&mut self, vbios: VbiosCoolingConfig) {
        if vbios != self.vbios && matches!(self.ownership, PmuFanOwnership::Loaded) {
            self.ownership = PmuFanOwnership::LoadUncertain;
        }
        self.vbios = vbios;
    }

    fn record_load(&mut self, reply: PmuFanLoadReply) -> PmuFanOwnership {
        match reply {
            PmuFanLoadReply::AckOk => {
                self.ownership = PmuFanOwnership::Loaded;
            }
            PmuFanLoadReply::Rejected(_) => {}
            PmuFanLoadReply::Uncertain(_) => {
                self.ownership = PmuFanOwnership::LoadUncertain;
            }
        }
        self.ownership
    }

    fn record_unload(&mut self, reply: PmuFanLoadReply) -> Result<(), u32> {
        match reply {
            PmuFanLoadReply::AckOk => {
                self.ownership = PmuFanOwnership::NotLoaded;
                Ok(())
            }
            PmuFanLoadReply::Rejected(st) => Err(st),
            PmuFanLoadReply::Uncertain(st) => {
                if matches!(self.ownership, PmuFanOwnership::Loaded) {
                    self.ownership = PmuFanOwnership::LoadUncertain;
                }
                Err(st)
            }
        }
    }
}

/// GV100 cooling eligibility and autonomous PMU fan ownership handle.
///
/// Authorizes cooling only for [`VbiosCoolingConfig::ConfirmedPassive`] (with no held PMU fan
/// ownership) or [`VbiosCoolingConfig::Active`] (`sci_fan: true`, requiring a policy-covered
/// active `SCI_FAN` cooler) with acknowledged autonomous [`PmuFanOwnership::Loaded`] on a ready,
/// non-failed [`crate::gpu::pmu_fbq::Transport`]. Missing or unparsed fan tables stay fail-closed
/// (`Unknown`), and teardown must issue `FAN_LOAD(false)` whenever [`Self::requires_unload`] holds.
///
/// The handle stores only the verified [`PmuFanIdentity`] and caches no VBIOS or ownership state;
/// the sole authoritative cooling record lives privately on [`crate::gpu::pmu_fbq::Transport`],
/// accessed transiently per call so other PMU clients (such as VOLT) can use the transport
/// between fan calls while multiple handles for the same GPU and generation always agree. Dropping
/// the handle does not unload PMU fan ownership.
///
/// ```compile_fail,E0599
/// use nv_rs_core::gpu::fan_cooler::{Gv100CoolingSession, PmuFanLoadReply};
/// fn replay(session: &mut Gv100CoolingSession) {
///     session.record_load(PmuFanLoadReply::AckOk);
/// }
/// ```
///
/// ```compile_fail,E0308
/// use nv_rs_core::gpu::fan_cooler::{Gv100CoolingSession, PmuFanIo, VbiosCoolingConfig};
/// use nv_rs_core::gpu::pmu_fbq::Transport;
/// fn inject(session: &mut Gv100CoolingSession, transport: &mut Transport, io: &impl PmuFanIo) {
///     let _ = session.set_vbios(transport, io, VbiosCoolingConfig::Active { sci_fan: true });
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Gv100CoolingSession {
    device: PmuFanIdentity,
}

impl Gv100CoolingSession {
    /// Bind a handle to a verified GPU and PMU generation without retaining either borrow.
    pub fn new(transport: &crate::gpu::pmu_fbq::Transport, io: &impl PmuFanIo) -> Option<Self> {
        io.pmu_fan_identity(transport).map(|device| Self { device })
    }

    /// Check the current provider before using this handle's cooling state.
    pub fn is_bound_to(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> bool {
        io.pmu_fan_identity(transport) == Some(self.device)
    }

    fn bound_state(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> Option<(VbiosCoolingConfig, PmuFanOwnership)> {
        self.is_bound_to(transport, io)
            .then(|| transport.fan_cooling().snapshot_for(self.device))
    }

    fn execute_bound(
        &self,
        transport: &mut crate::gpu::pmu_fbq::Transport,
        io: &mut impl PmuFanIo,
        load: bool,
    ) -> Option<PmuFanLoadReply> {
        self.is_bound_to(transport, io)
            .then(|| execute_pmu_fan_load(transport, io, load))
    }

    fn ownership_held_or_unbound(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> bool {
        self.ownership(transport, io)
            .is_none_or(PmuFanOwnership::is_held)
    }

    /// Record the result for the bound GPU and generation on the transport before returning the
    /// diagnostic reply.
    pub fn load_pmu_fan(
        &mut self,
        transport: &mut crate::gpu::pmu_fbq::Transport,
        io: &mut impl PmuFanIo,
    ) -> PmuFanLoadReply {
        let Some(reply) = self.execute_bound(transport, io, true) else {
            return PmuFanLoadReply::Rejected(crate::gpu::pmu_fbq::INVALID_STATE.0);
        };
        transport
            .fan_cooling_mut()
            .bind_device(self.device)
            .record_load(reply);
        reply
    }

    /// Only an acknowledged unload on this handle's GPU and generation releases ownership.
    pub fn unload_pmu_fan(
        &mut self,
        transport: &mut crate::gpu::pmu_fbq::Transport,
        io: &mut impl PmuFanIo,
    ) -> Result<(), u32> {
        let Some(reply) = self.execute_bound(transport, io, false) else {
            return Err(crate::gpu::pmu_fbq::INVALID_STATE.0);
        };
        transport
            .fan_cooling_mut()
            .bind_device(self.device)
            .record_unload(reply)
    }

    pub fn vbios(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> VbiosCoolingConfig {
        self.bound_state(transport, io)
            .map_or(VbiosCoolingConfig::Unknown, |(vbios, _)| vbios)
    }

    pub fn ownership(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> Option<PmuFanOwnership> {
        self.bound_state(transport, io)
            .map(|(_, ownership)| ownership)
    }

    /// Derives and updates the VBIOS cooling classification from `summary` on the bound transport
    /// without clearing held PMU fan ownership.
    ///
    /// Taking [`VbiosFanTableSummary`] prevents unchecked [`VbiosCoolingConfig`] injection from
    /// bypassing [`VbiosCoolingConfig::from_summary`]. If the derived classification changes while
    /// [`PmuFanOwnership::Loaded`] is held, ownership downgrades to
    /// [`PmuFanOwnership::LoadUncertain`] so a stale `FAN_LOAD` acknowledgement from an earlier
    /// classification cannot authorize boost until fresh confirmation, while preserving
    /// [`Self::requires_unload`] and [`Self::bars_direct_override`].
    ///
    /// Returns `Err(pmu_fbq::INVALID_STATE.0)` without mutating state if this handle is not
    /// currently bound to `(transport, io)`.
    pub fn set_vbios(
        &mut self,
        transport: &mut crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
        summary: VbiosFanTableSummary,
    ) -> Result<(), u32> {
        if !self.is_bound_to(transport, io) {
            return Err(crate::gpu::pmu_fbq::INVALID_STATE.0);
        }
        transport
            .fan_cooling_mut()
            .bind_device(self.device)
            .set_vbios(VbiosCoolingConfig::from_summary(summary));
        Ok(())
    }

    pub fn is_confirmed_passive(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> bool {
        matches!(
            self.vbios(transport, io),
            VbiosCoolingConfig::ConfirmedPassive
        )
    }

    pub fn has_active_sci_fan(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> bool {
        matches!(
            self.vbios(transport, io),
            VbiosCoolingConfig::Active { sci_fan: true }
        )
    }

    /// Whether autonomous cooling is confirmed for GV100 VOLT/P0 boost authorization.
    ///
    /// Confirmed passive boards stay authorized whenever no PMU fan ownership is held, regardless
    /// of transport readiness or failure. Active SCI boards require `Loaded` ownership on a ready,
    /// non-failed transport (`transport.is_ready() && !transport.has_failed()`).
    pub fn cooling_confirmed(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> bool {
        let Some((vbios, ownership)) = self.bound_state(transport, io) else {
            return false;
        };
        match vbios {
            VbiosCoolingConfig::ConfirmedPassive => !ownership.is_held(),
            VbiosCoolingConfig::Active { sci_fan: true } => {
                matches!(ownership, PmuFanOwnership::Loaded)
                    && transport.is_ready()
                    && !transport.has_failed()
            }
            VbiosCoolingConfig::Unknown | VbiosCoolingConfig::Active { sci_fan: false } => false,
        }
    }

    /// Whether teardown must issue `RM_PMU_RPC_ID_FAN_LOAD(false)` (`_nv027074rm`).
    ///
    /// Fails closed (`true`) when this handle is not currently bound to `(transport, io)`.
    pub fn requires_unload(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> bool {
        self.ownership_held_or_unbound(transport, io)
    }

    /// Whether direct CPU BAR0 fan overrides must remain barred because PMU fan ownership is
    /// still active or uncertain (until `FAN_LOAD(false)` returns confirmed `AckOk`).
    ///
    /// Fails closed (`true`) when this handle is not currently bound to `(transport, io)`.
    pub fn bars_direct_override(
        &self,
        transport: &crate::gpu::pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> bool {
        self.ownership_held_or_unbound(transport, io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockFanRegs {
        pwm0: u32,
        pwm1: u32,
        tach0: u32,
    }

    impl RegisterIo for MockFanRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_THERM_PWM0 => Ok(self.pwm0),
                NV_THERM_PWM1 => Ok(self.pwm1),
                NV_PMGR_TACH0 => Ok(self.tach0),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_THERM_PWM1 {
                self.pwm1 = value;
            }
            Ok(())
        }
    }

    #[test]
    fn fan_zero_rpm_hysteresis_pwm_and_tach_work() {
        let mut regs = MockFanRegs {
            pwm0: 1000,
            pwm1: 0,
            tach0: 1_620_000, // 2000 RPM
        };
        let mut fan = FanCoolerState::new();
        assert_eq!(fan.evaluate_curve(50), 0); // below 55C start threshold
        assert!(fan.evaluate_curve(60) >= 30); // spun up
        assert!(fan.evaluate_curve(50) >= 30); // hysteresis keeps spinning above 45C
        assert_eq!(fan.evaluate_curve(45), 0); // stops at <= 45C

        fan.mode = FanMode::ManualPercent(75);
        let pct = fan.evaluate_curve(40);
        assert_eq!(pct, 75);
        fan.apply_pwm_duty(&mut regs, pct).unwrap();
        assert_eq!(regs.pwm1, PWM1_SETTING_NEW_BIT | 750);
        assert_eq!(fan.read_tach_rpm(&mut regs).unwrap(), 2000);

        // Over-range max_duty_pct is clamped to 100%, and lost GPU reads fail cleanly.
        fan.mode = FanMode::AutoCurve;
        fan.max_duty_pct = 150;
        assert_eq!(fan.evaluate_curve(90), 100);
        regs.pwm0 = u32::MAX;
        regs.tach0 = u32::MAX;
        assert_eq!(fan.apply_pwm_duty(&mut regs, 50), Err(NvStatus(0x0f)));
        assert_eq!(fan.read_tach_rpm(&mut regs), Err(NvStatus(0x0f)));
    }

    #[test]
    fn shared_pwm_decodes_gm200_zero_rpm_and_active_duty() {
        // Physical MSI GeForce GTX 980 Ti (GM200, 10de:17c8 / 1462:3232) idle Zero Frozr:
        // 0x200d8 = 0x0100_00d8 (active, period 216), 0x200dc = 0x0000_0000 (0% duty).
        assert_eq!(read_live_pwm_fxp16(0x0100_00d8, 0x0000_0000), Some(0));
        // 50% duty (108 / 216) -> 0x8000 (UFXP16_16), 100% (216 / 216) -> 0x10000.
        assert_eq!(read_live_pwm_fxp16(0x0100_00d8, 0x0000_006c), Some(0x8000));
        assert_eq!(
            read_live_pwm_fxp16(0x0100_00d8, 0x0000_00d8),
            Some(0x1_0000)
        );
        // Duty above period clamps to 100%.
        assert_eq!(
            read_live_pwm_fxp16(0x0100_00d8, 0x0000_01ff),
            Some(0x1_0000)
        );
        // Headless / inactive PWM (bit 24 clear), zero period, or PRI error yields None.
        assert_eq!(read_live_pwm_fxp16(0x0000_00d8, 0x0000_006c), None);
        assert_eq!(read_live_pwm_fxp16(0x0100_0000, 0x0000_0000), None);
        assert_eq!(read_live_pwm_fxp16(0xbadf_5040, 0x0000_0000), None);
        assert_eq!(read_live_pwm_fxp16(0x0100_00d8, u32::MAX), None);
    }
}

#[cfg(test)]
mod gv100_pwm_source_tests {
    use super::*;

    pub(super) struct RoSciBar0Io {
        pub(super) sci_val: Result<u32, NvStatus>,
        pub(super) other_val: Result<u32, NvStatus>,
        pub(super) sci_reads: u32,
        pub(super) other_reads: u32,
        pub(super) writes: u32,
    }

    impl RoSciBar0Io {
        pub(super) fn new(
            sci_val: Result<u32, NvStatus>,
            other_val: Result<u32, NvStatus>,
        ) -> Self {
            Self {
                sci_val,
                other_val,
                sci_reads: 0,
                other_reads: 0,
                writes: 0,
            }
        }
    }

    impl RegisterIo for RoSciBar0Io {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == NV_PGC6_SCI_FAN_CFG0 {
                self.sci_reads += 1;
                self.sci_val
            } else {
                self.other_reads += 1;
                self.other_val
            }
        }

        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            Err(NvStatus(0x56))
        }
    }

    #[test]
    fn pwm_source_out_hw_enum_exhaustive_and_vid_exclusion() {
        const ACCEPTED: [(u8, PwmSource); 3] = [
            (0x59, PwmSource::PmgrFan),
            (0x5c, PwmSource::PmgrPwm),
            (0x5e, PwmSource::ThermPwm),
        ];
        for raw in 0u8..=u8::MAX {
            let expected = ACCEPTED
                .iter()
                .find_map(|&(code, src)| (code == raw).then_some(src));
            assert_eq!(
                PwmSource::from_out_hw_enum(raw),
                expected,
                "raw=0x{raw:02x}"
            );
        }
        // VID voltage-regulator PWM sources (`0x5d` -> 4, `0x57` -> 5) are excluded.
        assert_eq!(PwmSource::from_out_hw_enum(0x57), None);
        assert_eq!(PwmSource::from_out_hw_enum(0x5d), None);

        // Wire discriminants, clocks, masks, and MAXFAN flags (`[D]` 580.178.04).
        assert_eq!(PwmSource::PmgrFan as u8, 1);
        assert_eq!(PwmSource::PmgrPwm as u8, 2);
        assert_eq!(PwmSource::ThermPwm as u8, 3);
        assert_eq!(PwmSource::SciFan as u8, 10);

        assert!(!PwmSource::PmgrFan.is_sci_fan());
        assert!(!PwmSource::PmgrPwm.is_sci_fan());
        assert!(!PwmSource::ThermPwm.is_sci_fan());
        assert!(PwmSource::SciFan.is_sci_fan());

        assert!(!PwmSource::PmgrFan.supports_max_fan());
        assert!(!PwmSource::PmgrPwm.supports_max_fan());
        assert!(PwmSource::ThermPwm.supports_max_fan());
        assert!(PwmSource::SciFan.supports_max_fan());

        assert_eq!(PwmSource::PmgrFan.value_mask(), PMGR_PWM_VALUE_MASK);
        assert_eq!(PwmSource::PmgrPwm.value_mask(), PMGR_PWM_VALUE_MASK);
        assert_eq!(PwmSource::ThermPwm.value_mask(), 0x1fff);
        assert_eq!(PwmSource::SciFan.value_mask(), 0x1fff);

        assert_eq!(PwmSource::PmgrFan.pmu_pwm_clk_hz(), 108_000_000);
        assert_eq!(PwmSource::PmgrPwm.pmu_pwm_clk_hz(), 108_000_000);
        assert_eq!(PwmSource::ThermPwm.pmu_pwm_clk_hz(), 108_000_000);
        assert_eq!(PwmSource::SciFan.pmu_pwm_clk_hz(), 27_000_000);
    }

    #[test]
    fn pwm_source_pmu_raw_period_boundaries() {
        for src in [
            PwmSource::PmgrFan,
            PwmSource::PmgrPwm,
            PwmSource::ThermPwm,
            PwmSource::SciFan,
        ] {
            assert_eq!(src.pmu_raw_period(0), None);
            assert_eq!(src.pmu_raw_period(src.pmu_pwm_clk_hz()), Some(1));
            assert_eq!(src.pmu_raw_period(src.pmu_pwm_clk_hz() + 1), None);
            assert_eq!(src.pmu_raw_period(u32::MAX), None);
        }

        // Standard 25 kHz PWM frequency: 27 MHz -> 1080 ticks (SCI_FAN), 108 MHz -> 4320 ticks.
        assert_eq!(PwmSource::SciFan.pmu_raw_period(25_000), Some(1080));
        assert_eq!(PwmSource::ThermPwm.pmu_raw_period(25_000), Some(4320));
        assert_eq!(PwmSource::PmgrFan.pmu_raw_period(25_000), Some(4320));
        assert_eq!(PwmSource::PmgrPwm.pmu_raw_period(25_000), Some(4320));

        // Exact 13-bit (0x1fff = 8191) overflow boundaries:
        // SciFan: 27_000_000 / 3_296 = 8191 (ok), / 3_295 = 8194 (> 8191 -> None).
        assert_eq!(PwmSource::SciFan.pmu_raw_period(3_296), Some(0x1fff));
        assert_eq!(PwmSource::SciFan.pmu_raw_period(3_295), None);
        // ThermPwm: 108_000_000 / 13_184 = 8191 (ok), / 13_183 = 8192 (> 8191 -> None).
        assert_eq!(PwmSource::ThermPwm.pmu_raw_period(13_184), Some(0x1fff));
        assert_eq!(PwmSource::ThermPwm.pmu_raw_period(13_183), None);
        // PMGR (24-bit = 16_777_215): 108_000_000 / 7 = 15_428_571 (ok), / 6 = 18_000_000 (None).
        assert_eq!(PwmSource::PmgrFan.pmu_raw_period(7), Some(15_428_571));
        assert_eq!(PwmSource::PmgrFan.pmu_raw_period(6), None);
        assert_eq!(PwmSource::PmgrPwm.pmu_raw_period(7), Some(15_428_571));
        assert_eq!(PwmSource::PmgrPwm.pmu_raw_period(6), None);
    }

    #[test]
    fn sci_fan_cached_gpio_resolution_and_read_order() {
        // Static DCB precondition (`_nv051586rm`): strictly pin 16, off_enable == 1, on_enable == 1.
        for pin in [0u8, 15, 16, 17, 63, 64, 255] {
            for off_en in [0u8, 1, 2, 255] {
                for on_en in [0u8, 1, 2, 255] {
                    assert_eq!(
                        PwmSource::is_sci_fan_gpio_eligible(pin, off_en, on_en),
                        pin == SCI_FAN_GPIO_PIN && off_en == 1 && on_en == 1
                    );
                }
            }
        }

        // Failed outHwEnum lookup (`None`) and out-of-range pins (>= 64) perform zero BAR0 reads.
        let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE), Ok(0));
        assert_eq!(PwmSource::resolve_from_cached_gpio(&mut io, None), None);
        assert_eq!((io.sci_reads, io.other_reads, io.writes), (0, 0, 0));

        for pin in [64u8, 255] {
            let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE), Ok(0));
            assert_eq!(
                PwmSource::resolve_from_cached_gpio(
                    &mut io,
                    Some(CachedGpioPwmInput {
                        pin,
                        out_hw_enum: 0,
                        pin_enables: Some((1, 1)),
                    }),
                ),
                None
            );
            assert_eq!((io.sci_reads, io.other_reads, io.writes), (0, 0, 0));
        }

        // Non-zero cached selectors resolve without reading BAR0 (zero GPIO or SCI reads), even
        // when live BAR0 registers would return a conflicting selector (`0x00` or `0x59`).
        for (cached_sel, live_other, expected) in [
            (0x59, 0x00, Some(PwmSource::PmgrFan)),
            (0x5c, 0x59, Some(PwmSource::PmgrPwm)),
            (0x5e, 0x59, Some(PwmSource::ThermPwm)),
            // Cached VID (`0x57`, `0x5d`) and unknown (`0x01`, `0xff`) must never fall back to
            // live GPIO `0x00` / `SCI_FAN` or live `0x59`.
            (0x57, 0x00, None),
            (0x5d, 0x00, None),
            (0x01, 0x00, None),
            (0xff, 0x59, None),
        ] {
            let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x0438), Ok(live_other));
            assert_eq!(
                PwmSource::resolve_from_cached_gpio(
                    &mut io,
                    Some(CachedGpioPwmInput {
                        pin: SCI_FAN_GPIO_PIN,
                        out_hw_enum: cached_sel,
                        pin_enables: Some((1, 1)),
                    }),
                ),
                expected,
                "cached=0x{cached_sel:02x} live_other=0x{live_other:02x}"
            );
            assert_eq!((io.sci_reads, io.other_reads, io.writes), (0, 0, 0));
        }

        // Cached zero selector with missing/failed enable lookup (`pin_enables == None`) skips
        // `NV_PGC6_SCI_FAN_CFG0` (`_nv051586rm` `96db84..96dbee`): zero BAR0 reads, None.
        let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x0438), Ok(0x59));
        assert_eq!(
            PwmSource::resolve_from_cached_gpio(
                &mut io,
                Some(CachedGpioPwmInput {
                    pin: SCI_FAN_GPIO_PIN,
                    out_hw_enum: 0,
                    pin_enables: None,
                }),
            ),
            None
        );
        assert_eq!((io.sci_reads, io.other_reads, io.writes), (0, 0, 0));

        // Cached zero selector with successful enable lookup reads `NV_PGC6_SCI_FAN_CFG0` once
        // BEFORE checking pin == 16 and off_enable == on_enable == 1 (`_nv051586rm` `96db88..96dbb8`),
        // without ever reading live GPIO registers.
        for (pin, enables) in [
            (0u8, (1u8, 1u8)),
            (15, (1, 1)),
            (17, (1, 1)),
            (63, (1, 1)),
            (SCI_FAN_GPIO_PIN, (0, 1)),
            (SCI_FAN_GPIO_PIN, (1, 0)),
            (SCI_FAN_GPIO_PIN, (0, 0)),
            (SCI_FAN_GPIO_PIN, (2, 1)),
        ] {
            let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x0438), Ok(0x59));
            assert_eq!(
                PwmSource::resolve_from_cached_gpio(
                    &mut io,
                    Some(CachedGpioPwmInput {
                        pin,
                        out_hw_enum: 0,
                        pin_enables: Some(enables),
                    }),
                ),
                None,
                "pin={pin} enables={enables:?}"
            );
            assert_eq!((io.sci_reads, io.other_reads, io.writes), (1, 0, 0));
        }

        // Eligible pin 16 (`off_enable == 1`, `on_enable == 1`): requires bit 27 on a non-fault
        // word (`0xbadf_5040`, `0xbad0_0000`, and `u32::MAX` all have bit 27 set and must fail).
        for bad_sci in [
            Ok(0x0000_0438),
            Ok(0x07ff_ffff),
            Ok(0xbad0_0000),
            Ok(0xbadf_5040),
            Ok(u32::MAX),
            Err(NvStatus(0x0f)),
        ] {
            let mut io = RoSciBar0Io::new(bad_sci, Ok(0x59));
            assert_eq!(
                PwmSource::resolve_from_cached_gpio(
                    &mut io,
                    Some(CachedGpioPwmInput {
                        pin: SCI_FAN_GPIO_PIN,
                        out_hw_enum: 0,
                        pin_enables: Some((1, 1)),
                    }),
                ),
                None
            );
            assert_eq!((io.sci_reads, io.other_reads, io.writes), (1, 0, 0));
        }

        // Valid Volta SCI_FAN resolution (Quadro GV100 / TITAN V): cached zero selector is not
        // overridden by conflicting live GPIO (`0x59`), performs 1 SCI_FAN_CFG0 read, 0 writes.
        let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x0438), Ok(0x59));
        assert_eq!(
            PwmSource::resolve_from_cached_gpio(
                &mut io,
                Some(CachedGpioPwmInput {
                    pin: SCI_FAN_GPIO_PIN,
                    out_hw_enum: 0,
                    pin_enables: Some((1, 1)),
                }),
            ),
            Some(PwmSource::SciFan)
        );
        assert_eq!((io.sci_reads, io.other_reads, io.writes), (1, 0, 0));
    }
}

#[cfg(test)]
mod gv100_cooling_ownership_tests {
    extern crate std;
    use super::gv100_pwm_source_tests::RoSciBar0Io;
    use super::*;
    use crate::gpu::{pmu_fbq, pmu_irq_service, pmu_reply};
    use std::collections::BTreeMap;
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    const TEST_DEVICE: PmuFanIdentity = PmuFanIdentity {
        gpu_id: 1,
        generation: 1,
    };
    const FBQ_SURFACE_BYTES: usize = 0x1_0700;

    #[derive(Clone, Copy)]
    struct ScheduledReply {
        pass: u32,
        seq_override: Option<u8>,
        flags: u8,
        fw_status: u8,
        reply_byte4: u8,
    }

    struct FanFbqIo {
        surface: Vec<u8>,
        lpq_head: u32,
        msgq_head: u32,
        msgq_tail: u32,
        irq_stat: u32,
        irq_mask: u32,
        irq_dest: u32,
        next_msg_num: u16,
        passes: u32,
        replies: Vec<ScheduledReply>,
        device: PmuFanIdentity,
        paired: *const pmu_fbq::Transport,
        published: Vec<(u8, u8, u8)>,
        next_pass_raw_frames: Vec<[u8; pmu_fbq::MESSAGE_ELEMENT as usize]>,
        timeout_checks: Vec<NvStatus>,
        fail_doorbell: Option<NvStatus>,
        fail_cmd_write: Option<NvStatus>,
        fail_reply_read: Option<NvStatus>,
    }

    impl PmuFanIo for FanFbqIo {
        fn pmu_fan_identity(&self, transport: &pmu_fbq::Transport) -> Option<PmuFanIdentity> {
            core::ptr::eq(self.paired, transport).then_some(self.device)
        }
    }

    impl FanFbqIo {
        fn new_ready(heap_bytes: u16) -> (Self, std::boxed::Box<pmu_fbq::Transport>) {
            // Stable allocation models the transport field in the GPU's persistent storage.
            let mut transport = std::boxed::Box::<pmu_fbq::Transport>::default();
            let mut io = Self {
                surface: vec![0u8; FBQ_SURFACE_BYTES],
                lpq_head: 0,
                msgq_head: 1,
                msgq_tail: 0,
                irq_stat: 0,
                irq_mask: pmu_irq_service::BIT_MESSAGE,
                irq_dest: pmu_irq_service::BIT_MESSAGE,
                next_msg_num: 1,
                passes: 0,
                replies: Vec::new(),
                device: TEST_DEVICE,
                paired: &*transport,
                published: Vec::new(),
                next_pass_raw_frames: Vec::new(),
                timeout_checks: Vec::new(),
                fail_doorbell: None,
                fail_cmd_write: None,
                fail_reply_read: None,
            };
            let init = pmu_fbq::tests::init_message(&BTreeMap::from([(
                String::from("size"),
                u32::from(heap_bytes),
            )]));
            let start = pmu_fbq::MSGQ_OFFSET as usize;
            io.surface[start..start + init.len()].copy_from_slice(&init);

            assert_eq!(transport.receive_init(&mut io), Ok(NvStatus::OK));
            (io, transport)
        }

        fn lpq_element_offset(index: u32) -> usize {
            (pmu_fbq::LPQ_OFFSET + index * pmu_fbq::COMMAND_ELEMENT) as usize
        }

        fn queue_rpc_reply(&mut self, flags: u8, fw_status: u8) {
            self.replies.push(ScheduledReply {
                pass: self.passes + 1,
                seq_override: None,
                flags,
                fw_status,
                reply_byte4: pmu_fbq::STATUS_PRESET,
            });
        }

        fn next_number(&mut self) -> u16 {
            let num = self.next_msg_num;
            self.next_msg_num = num.wrapping_add(1);
            num
        }

        fn push_msg(&mut self, msg: [u8; pmu_fbq::MESSAGE_ELEMENT as usize]) {
            let pos = self.msgq_head;
            let off = (pmu_fbq::MSGQ_OFFSET + pos * pmu_fbq::MESSAGE_ELEMENT) as usize;
            self.surface[off..off + msg.len()].copy_from_slice(&msg);
            self.msgq_head = (pos + 1) % pmu_fbq::ELEMENTS;
            self.irq_stat |= pmu_irq_service::BIT_MESSAGE;
        }

        fn push_reply_msg(&mut self, seq: u8, flags: u8) {
            let num = self.next_number();
            self.push_msg(pmu_fbq::tests::message_element(
                pmu_fbq::UNIT_INIT,
                0x18,
                0x14,
                pmu_fbq::UNIT_INIT,
                4,
                seq,
                flags,
                num,
                0,
            ));
        }
    }

    impl pmu_fbq::Io for FanFbqIo {
        type Timeout = ();

        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                pmu_fbq::LPQ_HEAD => Ok(self.lpq_head),
                pmu_fbq::MSGQ_HEAD => Ok(self.msgq_head),
                pmu_fbq::MSGQ_TAIL => Ok(self.msgq_tail),
                pmu_irq_service::IRQSTAT => Ok(self.irq_stat),
                pmu_irq_service::IRQMASK => Ok(self.irq_mask),
                pmu_irq_service::IRQDEST => Ok(self.irq_dest),
                pmu_irq_service::MAILBOX0 => Ok(0),
                _ => Err(pmu_fbq::NOT_SUPPORTED),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                pmu_fbq::LPQ_HEAD => {
                    if let Some(err) = self.fail_doorbell {
                        return Err(err);
                    }
                    // Capture the staged unit, function and +0x10 byte even without a reply.
                    let at =
                        Self::lpq_element_offset(self.lpq_head) + pmu_fbq::REQUEST_OFFSET as usize;
                    self.published.push((
                        self.surface[at + 1],
                        self.surface[at + 2],
                        self.surface[at + 0x10],
                    ));
                    self.lpq_head = value;
                    Ok(())
                }
                pmu_fbq::MSGQ_TAIL => {
                    self.msgq_tail = value;
                    Ok(())
                }
                pmu_irq_service::IRQSCLR => {
                    self.irq_stat &= !value;
                    Ok(())
                }
                pmu_irq_service::IRQSSET => {
                    self.irq_stat |= value;
                    Ok(())
                }
                _ => Err(pmu_fbq::NOT_SUPPORTED),
            }
        }

        fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
            if offset < pmu_fbq::MSGQ_OFFSET
                && let Some(err) = self.fail_reply_read
            {
                return Err(err);
            }
            let at = offset as usize;
            out.copy_from_slice(&self.surface[at..at + out.len()]);
            Ok(())
        }

        fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
            let at = offset as usize;
            self.surface[at..at + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }

        fn surface_write_command(
            &mut self,
            offset: u32,
            header: &[u8; pmu_fbq::REQUEST_OFFSET as usize],
            request: &[u8],
        ) -> Result<(), NvStatus> {
            if let Some(err) = self.fail_cmd_write {
                return Err(err);
            }
            let at = offset as usize;
            let elem = pmu_fbq::COMMAND_ELEMENT as usize;
            self.surface[at..at + elem].fill(0);
            self.surface[at..at + header.len()].copy_from_slice(header);
            self.surface[at + header.len()..at + header.len() + request.len()]
                .copy_from_slice(request);
            Ok(())
        }

        fn bus_flush(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }

        fn timeout_start(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }

        fn timeout_check(&mut self, _: &mut (), _line: u32) -> Result<NvStatus, NvStatus> {
            Ok(if self.timeout_checks.is_empty() {
                NvStatus::OK
            } else {
                self.timeout_checks.remove(0)
            })
        }

        fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
            self.passes += 1;
            let mut delivered = false;
            let pass = self.passes;
            let mut due = Vec::new();
            let mut remaining = Vec::new();
            for r in self.replies.drain(..) {
                if r.pass == pass {
                    due.push(r);
                } else {
                    remaining.push(r);
                }
            }
            self.replies = remaining;
            for r in due {
                let idx = (self.lpq_head + pmu_fbq::ELEMENTS - 1) % pmu_fbq::ELEMENTS;
                let elem_off = Self::lpq_element_offset(idx);
                let seq = r.seq_override.unwrap_or(self.surface[elem_off + 0xb]);
                if r.seq_override.is_none() {
                    let req_off = elem_off + pmu_fbq::REQUEST_OFFSET as usize;
                    self.surface[req_off + 4] = r.reply_byte4;
                    self.surface[req_off + 5] = r.fw_status;
                }
                self.push_reply_msg(seq, r.flags);
                delivered = true;
            }
            for msg in core::mem::take(&mut self.next_pass_raw_frames) {
                self.push_msg(msg);
                delivered = true;
            }
            Ok(delivered)
        }

        fn init_done(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }

        fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
            Ok(())
        }

        fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
            Ok(None)
        }

        fn event_time(&mut self) -> Result<u32, NvStatus> {
            Ok(0)
        }

        fn event(
            &mut self,
            _handler: Option<&'static crate::gpu::pmu_events::Handler>,
            _message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
        ) -> Result<NvStatus, NvStatus> {
            Ok(NvStatus::OK)
        }
    }

    const fn verified_summary(
        active_cooler_mask: u32,
        active_policy_mask: u32,
        policy_target_cooler_mask: u32,
        active_sci_fan_cooler_mask: u32,
    ) -> VbiosFanTableSummary {
        VbiosFanTableSummary {
            evidence: VbiosFanTableEvidence::Verified,
            active_cooler_mask,
            unrecognized_cooler_present: false,
            active_policy_mask,
            policy_target_cooler_mask,
            unrecognized_policy_present: false,
            active_sci_fan_cooler_mask,
        }
    }

    const PASSIVE_SUMMARY: VbiosFanTableSummary = verified_summary(0, 0, 0, 0);
    const ACTIVE_NON_SCI_SUMMARY: VbiosFanTableSummary = verified_summary(0b01, 0b01, 0b01, 0);
    const ACTIVE_SCI_SUMMARY: VbiosFanTableSummary = verified_summary(0b01, 0b01, 0b01, 0b01);

    const fn summary_for(cfg: VbiosCoolingConfig) -> VbiosFanTableSummary {
        match cfg {
            VbiosCoolingConfig::Unknown => VbiosFanTableSummary {
                evidence: VbiosFanTableEvidence::MissingOrInvalid,
                ..PASSIVE_SUMMARY
            },
            VbiosCoolingConfig::ConfirmedPassive => PASSIVE_SUMMARY,
            VbiosCoolingConfig::Active { sci_fan: false } => ACTIVE_NON_SCI_SUMMARY,
            VbiosCoolingConfig::Active { sci_fan: true } => ACTIVE_SCI_SUMMARY,
        }
    }

    fn execute_volt_rpc(
        transport: &mut pmu_fbq::Transport,
        io: &mut FanFbqIo,
        timeout: bool,
    ) -> Result<NvStatus, NvStatus> {
        let mut rpc = crate::gpu::pmu_volt::build_volt_rail_get_voltage_rpc(0);
        if timeout {
            io.timeout_checks = vec![pmu_fbq::TIMEOUT];
        } else {
            io.queue_rpc_reply(0, 0);
        }
        transport.execute(io, &mut rpc)
    }

    fn session_tuple(
        sess: &Gv100CoolingSession,
        transport: &pmu_fbq::Transport,
        io: &impl PmuFanIo,
    ) -> (Option<PmuFanOwnership>, bool, bool, bool) {
        (
            sess.ownership(transport, io),
            sess.requires_unload(transport, io),
            sess.bars_direct_override(transport, io),
            sess.cooling_confirmed(transport, io),
        )
    }

    fn new_configured_session(
        summary: VbiosFanTableSummary,
    ) -> (
        FanFbqIo,
        std::boxed::Box<pmu_fbq::Transport>,
        Gv100CoolingSession,
    ) {
        let (io, mut transport) = FanFbqIo::new_ready(0x200);
        let mut sess = Gv100CoolingSession::new(&transport, &io).unwrap();
        assert_eq!(sess.set_vbios(&mut transport, &io, summary), Ok(()));
        (io, transport, sess)
    }

    #[test]
    fn pmu_fan_load_rpc_wire_layout_matches_stock_nv013281rm() {
        let mut expected_load = [0u8; PMU_RPC_SIZE_FAN_LOAD];
        expected_load[1] = 0x12; // RM_PMU_UNIT_FAN
        expected_load[2] = 0x01; // RM_PMU_RPC_ID_FAN_LOAD
        expected_load[0x10] = 1; // bLoad = true
        assert_eq!(build_pmu_fan_load_rpc(true), expected_load);

        let mut expected_unload = expected_load;
        expected_unload[0x10] = 0; // bLoad = false
        assert_eq!(build_pmu_fan_load_rpc(false), expected_unload);
    }

    #[test]
    fn classify_pmu_fan_load_reply_separates_pre_post_publication_and_copy_evidence() {
        // Confirmed acknowledgement requires Ok(OK), published == true, !transport_failed,
        // and affirmative reply_copied == true.
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::OK), true, false, true),
            PmuFanLoadReply::AckOk
        );
        // Published Ok(OK) without copied full reply (e.g. short reply flags & 2 != 0) or on a
        // failed transport is Uncertain.
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::OK), true, false, false),
            PmuFanLoadReply::Uncertain(0x8000_0000)
        );
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::OK), true, true, true),
            PmuFanLoadReply::Uncertain(0x8000_0000)
        );
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::OK), true, true, false),
            PmuFanLoadReply::Uncertain(0x8000_0000)
        );
        // Unpublished Ok(OK) never reached PMU -> Rejected(0) across all flag combinations.
        for failed in [false, true] {
            for copied in [false, true] {
                assert_eq!(
                    classify_pmu_fan_load_reply(Ok(NvStatus::OK), false, failed, copied),
                    PmuFanLoadReply::Rejected(0)
                );
            }
        }

        // Both unanswered published host wait timeouts (`#1993` `cancel_published`, leaving
        // `transport.has_failed() == false`) and firmware replies `0x04`/`0x13`
        // (`pmu_reply::firmware_status`) map to `0x65` (`pmu_fbq::TIMEOUT`). Published `0x65`
        // stays Uncertain regardless of reply_copied or transport_failed.
        let fw_timeout_04 = pmu_reply::firmware_status(0x04);
        let fw_timeout_13 = pmu_reply::firmware_status(0x13);
        assert_eq!(fw_timeout_04, pmu_fbq::TIMEOUT);
        assert_eq!(fw_timeout_13, pmu_fbq::TIMEOUT);
        for st in [pmu_fbq::TIMEOUT, fw_timeout_04, fw_timeout_13] {
            for failed in [false, true] {
                for copied in [false, true] {
                    let reply = classify_pmu_fan_load_reply(Ok(st), true, failed, copied);
                    assert_eq!(reply, PmuFanLoadReply::Uncertain(0x8000_0000 | st.0));
                }
            }
            let reply = classify_pmu_fan_load_reply(Ok(st), true, false, false);
            let (io, mut transport, s_load) = new_configured_session(ACTIVE_SCI_SUMMARY);
            assert_eq!(
                transport.fan_cooling_mut().record_load(reply),
                PmuFanOwnership::LoadUncertain
            );
            assert_eq!(
                session_tuple(&s_load, &transport, &io),
                (Some(PmuFanOwnership::LoadUncertain), true, true, false)
            );

            let (io, mut transport, s_unload) = new_configured_session(ACTIVE_SCI_SUMMARY);
            assert_eq!(
                transport
                    .fan_cooling_mut()
                    .record_load(PmuFanLoadReply::AckOk),
                PmuFanOwnership::Loaded
            );
            assert_eq!(
                transport.fan_cooling_mut().record_unload(reply),
                Err(0x8000_0000 | st.0)
            );
            assert_eq!(
                session_tuple(&s_unload, &transport, &io),
                (Some(PmuFanOwnership::LoadUncertain), true, true, false)
            );
        }

        // Pre-doorbell queue/heap wait timeout (`published == false`) never reached PMU.
        for failed in [false, true] {
            for copied in [false, true] {
                assert_eq!(
                    classify_pmu_fan_load_reply(Ok(pmu_fbq::TIMEOUT), false, failed, copied),
                    PmuFanLoadReply::Rejected(pmu_fbq::TIMEOUT.0)
                );
            }
        }

        // Explicit non-OK firmware rejection requires copied full reply on healthy transport;
        // without copy evidence or on failed transport after publication it becomes Uncertain.
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::NOT_SUPPORTED), true, false, true),
            PmuFanLoadReply::Rejected(NvStatus::NOT_SUPPORTED.0)
        );
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::NOT_SUPPORTED), true, false, false),
            PmuFanLoadReply::Uncertain(0x8000_0000 | NvStatus::NOT_SUPPORTED.0)
        );
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::NOT_SUPPORTED), true, true, true),
            PmuFanLoadReply::Uncertain(0x8000_0000 | NvStatus::NOT_SUPPORTED.0)
        );
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(pmu_fbq::NOT_READY), false, false, false),
            PmuFanLoadReply::Rejected(pmu_fbq::NOT_READY.0)
        );

        // Pre-publication Err (`published == false`) returns Rejected(st) across both transport
        // states: never establishes new PMU ownership, while preserving held state & diagnostics.
        for transport_failed in [false, true] {
            let pre_pub = classify_pmu_fan_load_reply(
                Err(pmu_fbq::INVALID_STATE),
                false,
                transport_failed,
                false,
            );
            assert_eq!(pre_pub, PmuFanLoadReply::Rejected(pmu_fbq::INVALID_STATE.0));

            let (io, mut transport, fresh) = new_configured_session(ACTIVE_SCI_SUMMARY);
            assert_eq!(
                transport.fan_cooling_mut().record_load(pre_pub),
                PmuFanOwnership::NotLoaded
            );
            assert_eq!(
                session_tuple(&fresh, &transport, &io),
                (Some(PmuFanOwnership::NotLoaded), false, false, false)
            );

            for (seed_reply, held_owner) in [
                (PmuFanLoadReply::AckOk, PmuFanOwnership::Loaded),
                (
                    PmuFanLoadReply::Uncertain(0x8000_0065),
                    PmuFanOwnership::LoadUncertain,
                ),
            ] {
                let (io, mut transport, dup) = new_configured_session(ACTIVE_SCI_SUMMARY);
                assert_eq!(
                    transport.fan_cooling_mut().record_load(seed_reply),
                    held_owner
                );
                assert_eq!(transport.fan_cooling_mut().record_load(pre_pub), held_owner);
                assert_eq!(
                    session_tuple(&dup, &transport, &io),
                    (
                        Some(held_owner),
                        true,
                        true,
                        held_owner == PmuFanOwnership::Loaded
                    )
                );

                let (io, mut transport, unl) = new_configured_session(ACTIVE_SCI_SUMMARY);
                assert_eq!(
                    transport.fan_cooling_mut().record_load(seed_reply),
                    held_owner
                );
                assert_eq!(
                    transport.fan_cooling_mut().record_unload(pre_pub),
                    Err(pmu_fbq::INVALID_STATE.0)
                );
                assert_eq!(
                    session_tuple(&unl, &transport, &io),
                    (
                        Some(held_owner),
                        true,
                        true,
                        held_owner == PmuFanOwnership::Loaded
                    )
                );
            }

            // Published Err (`published == true`): post-doorbell I/O error is Uncertain across
            // both transport states and copy states.
            for copied in [false, true] {
                let post_pub = classify_pmu_fan_load_reply(
                    Err(pmu_fbq::INVALID_STATE),
                    true,
                    transport_failed,
                    copied,
                );
                assert_eq!(
                    post_pub,
                    PmuFanLoadReply::Uncertain(0x8000_0000 | pmu_fbq::INVALID_STATE.0)
                );
            }
            let post_pub = classify_pmu_fan_load_reply(
                Err(pmu_fbq::INVALID_STATE),
                true,
                transport_failed,
                false,
            );
            let (io, mut transport, fresh_pub) = new_configured_session(ACTIVE_SCI_SUMMARY);
            assert_eq!(
                transport.fan_cooling_mut().record_load(post_pub),
                PmuFanOwnership::LoadUncertain
            );
            assert_eq!(
                session_tuple(&fresh_pub, &transport, &io),
                (Some(PmuFanOwnership::LoadUncertain), true, true, false)
            );

            let (io, mut transport, loaded_pub) = new_configured_session(ACTIVE_SCI_SUMMARY);
            assert_eq!(
                transport
                    .fan_cooling_mut()
                    .record_load(PmuFanLoadReply::AckOk),
                PmuFanOwnership::Loaded
            );
            assert_eq!(
                transport.fan_cooling_mut().record_unload(post_pub),
                Err(0x8000_0000 | pmu_fbq::INVALID_STATE.0)
            );
            assert_eq!(
                session_tuple(&loaded_pub, &transport, &io),
                (Some(PmuFanOwnership::LoadUncertain), true, true, false)
            );
        }
    }

    #[test]
    fn execute_pmu_fan_load_real_transport_full_vs_short_replies_and_irq_gate() {
        // Exhaustive 256-status sweep across both directions (`load=true/false`) and both reply
        // copy modes (`flags=0` full caller copy vs `flags=2` 16-byte private-stack short copy)
        // on a real `pmu_fbq::Transport`.
        let (mut io, mut transport) = FanFbqIo::new_ready(0x200);
        for load in [true, false] {
            for fw_status in 0u8..=u8::MAX {
                // Full copy (`flags = 0`): leaves byte 4 at STATUS_PRESET (0x1b) on odd statuses
                // to prove affirmative copy evidence never relies on an unproved byte-4 rule.
                io.passes = 0;
                io.replies = vec![ScheduledReply {
                    pass: 1,
                    seq_override: None,
                    flags: 0,
                    fw_status,
                    reply_byte4: if (fw_status & 1) == 0 {
                        0
                    } else {
                        pmu_fbq::STATUS_PRESET
                    },
                }];
                let full_reply = execute_pmu_fan_load(&mut transport, &mut io, load);
                let mapped = match pmu_reply::firmware_status(fw_status) {
                    NvStatus(0x2a) => pmu_fbq::NOT_SUPPORTED,
                    st => st,
                };
                let expected_full = if mapped == NvStatus::OK {
                    PmuFanLoadReply::AckOk
                } else if mapped == pmu_fbq::TIMEOUT {
                    PmuFanLoadReply::Uncertain(0x8000_0000 | mapped.0)
                } else {
                    PmuFanLoadReply::Rejected(mapped.0)
                };
                assert_eq!(
                    full_reply, expected_full,
                    "full flags=0 load={load} fw=0x{fw_status:02x}"
                );

                // Short copy (`flags = 2`): Transport::copy_reply reads 16 B privately and leaves
                // caller's 20 B request untouched -> execute returns Ok(OK), but observer proves
                // no full copy occurred -> ALWAYS Uncertain(0x8000_0000) across all 256 statuses.
                io.passes = 0;
                io.replies = vec![ScheduledReply {
                    pass: 1,
                    seq_override: None,
                    flags: 2,
                    fw_status,
                    reply_byte4: 0,
                }];
                let short_reply = execute_pmu_fan_load(&mut transport, &mut io, load);
                assert_eq!(
                    short_reply,
                    PmuFanLoadReply::Uncertain(0x8000_0000),
                    "short flags=2 load={load} fw=0x{fw_status:02x}"
                );
            }
        }

        // Verify session effects for both directions, fresh and held, on full vs short replies
        // (including with `pmu_irq_service::Gate::running(STATE_INIT_DONE)` enabled).
        for use_irq_gate in [false, true] {
            let (mut io, mut transport, mut fresh) = new_configured_session(ACTIVE_SCI_SUMMARY);
            if use_irq_gate {
                transport.interrupt_entry = Some(pmu_irq_service::Gate::running(
                    pmu_irq_service::STATE_INIT_DONE,
                ));
            }

            io.queue_rpc_reply(2, 4);
            assert_eq!(
                fresh.load_pmu_fan(&mut transport, &mut io),
                PmuFanLoadReply::Uncertain(0x8000_0000)
            );
            assert_eq!(
                session_tuple(&fresh, &transport, &io),
                (Some(PmuFanOwnership::LoadUncertain), true, true, false)
            );

            // Begin each ambiguous unload with a newly confirmed load.
            for (flags, fw_status, diagnostic) in [
                (2, 0, 0x8000_0000),
                (2, 4, 0x8000_0000),
                (0, 4, 0x8000_0065),
            ] {
                io.queue_rpc_reply(0, 0);
                assert_eq!(
                    fresh.load_pmu_fan(&mut transport, &mut io),
                    PmuFanLoadReply::AckOk
                );
                assert!(fresh.cooling_confirmed(&transport, &io));

                io.queue_rpc_reply(flags, fw_status);
                assert_eq!(
                    fresh.unload_pmu_fan(&mut transport, &mut io),
                    Err(diagnostic)
                );
                assert_eq!(
                    session_tuple(&fresh, &transport, &io),
                    (Some(PmuFanOwnership::LoadUncertain), true, true, false)
                );
            }

            io.queue_rpc_reply(0, 0);
            assert_eq!(fresh.unload_pmu_fan(&mut transport, &mut io), Ok(()));
            assert_eq!(
                session_tuple(&fresh, &transport, &io),
                (Some(PmuFanOwnership::NotLoaded), false, false, false)
            );
            assert_eq!(
                io.published,
                [1, 1, 0, 1, 0, 1, 0, 0].map(|load| (0x12, 1, load))
            );
        }

        // Pre-doorbell failures (`write32` Err, command write Err, failed transport) stay Rejected
        // and never establish phantom ownership; copy error after doorbell stays Uncertain.
        let (mut io, mut transport) = FanFbqIo::new_ready(0x200);
        io.fail_doorbell = Some(pmu_fbq::INVALID_STATE);
        assert_eq!(
            execute_pmu_fan_load(&mut transport, &mut io, true),
            PmuFanLoadReply::Rejected(pmu_fbq::INVALID_STATE.0)
        );
        assert!(!transport.last_execute_published());
        io.fail_doorbell = None;

        io.fail_cmd_write = Some(pmu_fbq::INVALID_STATE);
        assert_eq!(
            execute_pmu_fan_load(&mut transport, &mut io, true),
            PmuFanLoadReply::Rejected(pmu_fbq::INVALID_STATE.0)
        );
        assert!(!transport.last_execute_published());
        io.fail_cmd_write = None;

        // Post-doorbell reply copy error (`surface_read` Err) -> Uncertain(0x8000_0040).
        io.fail_reply_read = Some(pmu_fbq::INVALID_STATE);
        io.passes = 0;
        io.replies = vec![ScheduledReply {
            pass: 1,
            seq_override: None,
            flags: 0,
            fw_status: 0,
            reply_byte4: 0,
        }];
        assert_eq!(
            execute_pmu_fan_load(&mut transport, &mut io, true),
            PmuFanLoadReply::Uncertain(0x8000_0000 | pmu_fbq::INVALID_STATE.0)
        );
        assert!(transport.last_execute_published());
        io.fail_reply_read = None;

        // Post-doorbell host timeout (`#1993` cancel_published) on seq 1 followed by seq 2 unload
        // where seq 1's late reply retires before seq 2's explicit rejection (`fw=1 -> 0x56`):
        // seq 1's late reply cannot falsely satisfy seq 2.
        let (mut io, mut transport) = FanFbqIo::new_ready(0x200);
        io.passes = 0;
        io.replies.clear();
        io.timeout_checks = vec![pmu_fbq::TIMEOUT];
        let r_to = execute_pmu_fan_load(&mut transport, &mut io, true);
        assert_eq!(r_to, PmuFanLoadReply::Uncertain(0x8000_0065));
        assert!(transport.last_execute_published());
        assert!(!transport.has_failed());

        io.passes = 0;
        io.timeout_checks.clear();
        io.replies = vec![
            ScheduledReply {
                pass: 1,
                seq_override: Some(1),
                flags: 0,
                fw_status: 0,
                reply_byte4: 0,
            },
            ScheduledReply {
                pass: 2,
                seq_override: None,
                flags: 0,
                fw_status: 1, // NOT_SUPPORTED
                reply_byte4: 0,
            },
        ];
        assert_eq!(
            execute_pmu_fan_load(&mut transport, &mut io, false),
            PmuFanLoadReply::Rejected(NvStatus::NOT_SUPPORTED.0)
        );

        // Heap-exhausted pre-doorbell timeout (`MEMORY_CHECK_LINE`): 8 unanswered 0x40-byte blocks
        // exhaust a 0x200-byte heap, so the 9th call times out pre-doorbell (`Rejected(0x65)`).
        let (mut io, mut transport) = FanFbqIo::new_ready(0x200);
        for _ in 0..8 {
            io.passes = 0;
            io.replies.clear();
            io.timeout_checks = vec![pmu_fbq::TIMEOUT];
            assert_eq!(
                execute_pmu_fan_load(&mut transport, &mut io, true),
                PmuFanLoadReply::Uncertain(0x8000_0065)
            );
        }
        io.passes = 0;
        io.replies.clear();
        io.timeout_checks = vec![pmu_fbq::TIMEOUT];
        assert_eq!(
            execute_pmu_fan_load(&mut transport, &mut io, true),
            PmuFanLoadReply::Rejected(pmu_fbq::TIMEOUT.0)
        );
        assert!(!transport.last_execute_published());

        // Marked-failed transport rejects pre-doorbell without establishing ownership.
        transport.mark_failed();
        assert_eq!(
            execute_pmu_fan_load(&mut transport, &mut io, true),
            PmuFanLoadReply::Rejected(pmu_fbq::INVALID_STATE.0)
        );
        assert!(!transport.last_execute_published());

        // Truncated reply after a 24-byte non-reply event carrying matching sequence/flags=0
        // (with LPQ bytes untouched) under gated IRQ service must refuse and return Uncertain for
        // both fresh load and held unload (never false AckOk).
        for (size, length, foreign_seq) in [(16u8, 12u16, 2u8), (20, 16, 2), (21, 17, 1)] {
            for load in [true, false] {
                let (mut io, mut transport, mut sess) = new_configured_session(ACTIVE_SCI_SUMMARY);
                transport.interrupt_entry = Some(pmu_irq_service::Gate::running(
                    pmu_irq_service::STATE_INIT_DONE,
                ));
                if !load {
                    io.queue_rpc_reply(0, 0);
                    assert_eq!(
                        sess.load_pmu_fan(&mut transport, &mut io),
                        PmuFanLoadReply::AckOk
                    );
                    assert!(sess.cooling_confirmed(&transport, &io));
                }
                let expected_seq = if load { 1 } else { 2 };
                let n1 = io.next_number();
                let n2 = io.next_number();
                io.next_pass_raw_frames = vec![
                    pmu_fbq::tests::message_element(
                        pmu_fbq::UNIT_INIT,
                        0x18,
                        0x14,
                        pmu_fbq::UNIT_INIT,
                        5,
                        expected_seq,
                        0,
                        n1,
                        0,
                    ),
                    pmu_fbq::tests::message_element(
                        pmu_fbq::UNIT_INIT,
                        size,
                        length,
                        pmu_fbq::UNIT_INIT,
                        4,
                        foreign_seq,
                        2,
                        n2,
                        0,
                    ),
                ];
                if load {
                    assert_eq!(
                        sess.load_pmu_fan(&mut transport, &mut io),
                        PmuFanLoadReply::Uncertain(0x8000_0000 | pmu_fbq::NOT_SUPPORTED.0),
                        "truncated load size={size} len={length} seq={foreign_seq}"
                    );
                } else {
                    assert_eq!(
                        sess.unload_pmu_fan(&mut transport, &mut io),
                        Err(0x8000_0000 | pmu_fbq::NOT_SUPPORTED.0),
                        "truncated unload size={size} len={length} seq={foreign_seq}"
                    );
                }
                assert_eq!(
                    session_tuple(&sess, &transport, &io),
                    (Some(PmuFanOwnership::LoadUncertain), true, true, false)
                );
            }
        }
    }

    #[test]
    fn vbios_cooling_summary_requires_policy_covered_sci_cooler_in_cooler_index_space() {
        // Default evidence is MissingOrInvalid -> Unknown, never ConfirmedPassive.
        assert_eq!(
            VbiosFanTableSummary::default().evidence,
            VbiosFanTableEvidence::MissingOrInvalid
        );
        assert_eq!(
            VbiosCoolingConfig::from_summary(VbiosFanTableSummary::default()),
            VbiosCoolingConfig::Unknown
        );

        // Two active coolers resolved via cached-GPIO (`0 = PmgrFan`, `1 = SciFan`) and swapped
        // control (`0 = SciFan`, `1 = PmgrFan`). Policy slots (`0` -> mask `1`, `2` -> mask `4`,
        // `1` -> mask `2`) live in policy slot space while targets and SCI bits live in cooler
        // index space (`0` -> mask `1`, `1` -> mask `2`).
        let mut bar0 = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x438), Ok(0x59));
        let non_sci = PwmSource::resolve_from_cached_gpio(
            &mut bar0,
            Some(CachedGpioPwmInput {
                pin: 10,
                out_hw_enum: 0x59,
                pin_enables: Some((1, 1)),
            }),
        );
        let sci = PwmSource::resolve_from_cached_gpio(
            &mut bar0,
            Some(CachedGpioPwmInput {
                pin: SCI_FAN_GPIO_PIN,
                out_hw_enum: 0,
                pin_enables: Some((1, 1)),
            }),
        );
        assert_eq!(
            (non_sci, sci),
            (Some(PwmSource::PmgrFan), Some(PwmSource::SciFan))
        );
        assert_eq!((bar0.sci_reads, bar0.other_reads, bar0.writes), (1, 0, 0));

        let cooler_masks = [
            // Cooler 0 non-SCI, Cooler 1 SCI (`0b10`)
            (u32::from(non_sci.is_some_and(PwmSource::is_sci_fan)))
                | (u32::from(sci.is_some_and(PwmSource::is_sci_fan)) << 1),
            // Swapped control: Cooler 0 SCI (`0b01`), Cooler 1 non-SCI
            (u32::from(sci.is_some_and(PwmSource::is_sci_fan)))
                | (u32::from(non_sci.is_some_and(PwmSource::is_sci_fan)) << 1),
        ];
        assert_eq!(cooler_masks, [0b10, 0b01]);

        for sci_cooler_mask in cooler_masks {
            for policy_slot in [0u32, 1, 2] {
                for target_cooler in [0u32, 1] {
                    let target_mask = 1u32 << target_cooler;
                    let summary =
                        verified_summary(0b11, 1u32 << policy_slot, target_mask, sci_cooler_mask);
                    let expect_sci = (target_mask & sci_cooler_mask) != 0;
                    assert_eq!(
                        VbiosCoolingConfig::from_summary(summary),
                        VbiosCoolingConfig::Active {
                            sci_fan: expect_sci
                        },
                        "sci_mask=0b{sci_cooler_mask:b} policy_slot={policy_slot} target={target_cooler}"
                    );

                    // Verify end-to-end session authorization through FAN_LOAD AckOk and unload.
                    let (mut io, mut transport, mut sess) = new_configured_session(summary);
                    assert_eq!(sess.has_active_sci_fan(&transport, &io), expect_sci);
                    assert!(!sess.cooling_confirmed(&transport, &io));

                    io.queue_rpc_reply(0, 0);
                    assert_eq!(
                        sess.load_pmu_fan(&mut transport, &mut io),
                        PmuFanLoadReply::AckOk
                    );
                    assert_eq!(
                        session_tuple(&sess, &transport, &io),
                        (Some(PmuFanOwnership::Loaded), true, true, expect_sci)
                    );

                    io.queue_rpc_reply(0, 0);
                    assert_eq!(sess.unload_pmu_fan(&mut transport, &mut io), Ok(()));
                    assert_eq!(
                        session_tuple(&sess, &transport, &io),
                        (Some(PmuFanOwnership::NotLoaded), false, false, false)
                    );
                }
            }

            // Two policies (slots 0 and 2) covering both coolers authorize because the SCI cooler
            // is covered.
            let both_covered = verified_summary(0b11, (1 << 0) | (1 << 2), 0b11, sci_cooler_mask);
            assert_eq!(
                VbiosCoolingConfig::from_summary(both_covered),
                VbiosCoolingConfig::Active { sci_fan: true }
            );
        }

        // Mismatched / orphan / impossible summaries fail closed to Unknown even after AckOk.
        for bad in [
            verified_summary(0b11, 0b001, 0b100, 0b10), // orphan policy target (cooler 2 inactive)
            verified_summary(0b01, 0b01, 0b01, 0b10),   // phantom SCI cooler outside active mask
            verified_summary(0b11, 0b100, 0, 0b10),     // active policy with zero target coolers
            verified_summary(0b11, 0, 0b10, 0b10),      // target cooler with zero active policies
            verified_summary(0b11, 0b100, 0b11, 0b10),  // 1 policy claiming 2 distinct targets
            verified_summary(0b11, 0, 0, 0b10),         // active coolers with no policies
            VbiosFanTableSummary {
                evidence: VbiosFanTableEvidence::MissingOrInvalid,
                ..verified_summary(0b11, 0b100, 0b10, 0b10)
            },
        ] {
            assert_eq!(
                VbiosCoolingConfig::from_summary(bad),
                VbiosCoolingConfig::Unknown,
                "bad={bad:?}"
            );
            let (mut io, mut transport, mut sess) = new_configured_session(bad);
            io.queue_rpc_reply(0, 0);
            assert_eq!(
                sess.load_pmu_fan(&mut transport, &mut io),
                PmuFanLoadReply::AckOk
            );
            assert!(!sess.cooling_confirmed(&transport, &io));
        }

        // Exhaustive 2,048-case sweep over two-cooler masks, policy slots {0, 2}, targets, SCI
        // bits, and flags checking variant postconditions and exact combinatorial counts.
        let mut counts = (0u32, 0u32, 0u32, 0u32);
        for verified in [false, true] {
            for active_cooler_mask in 0u32..4 {
                for unrecognized_cooler_present in [false, true] {
                    for active_policy_mask in [0u32, 0b001, 0b100, 0b101] {
                        for policy_target_cooler_mask in 0u32..4 {
                            for unrecognized_policy_present in [false, true] {
                                for active_sci_fan_cooler_mask in 0u32..4 {
                                    let summary = VbiosFanTableSummary {
                                        evidence: if verified {
                                            VbiosFanTableEvidence::Verified
                                        } else {
                                            VbiosFanTableEvidence::MissingOrInvalid
                                        },
                                        active_cooler_mask,
                                        unrecognized_cooler_present,
                                        active_policy_mask,
                                        policy_target_cooler_mask,
                                        unrecognized_policy_present,
                                        active_sci_fan_cooler_mask,
                                    };
                                    match VbiosCoolingConfig::from_summary(summary) {
                                        VbiosCoolingConfig::ConfirmedPassive => {
                                            counts.0 += 1;
                                            assert!(verified);
                                            assert!(!unrecognized_cooler_present);
                                            assert!(!unrecognized_policy_present);
                                            assert_eq!(
                                                (
                                                    active_cooler_mask,
                                                    active_policy_mask,
                                                    policy_target_cooler_mask,
                                                    active_sci_fan_cooler_mask,
                                                ),
                                                (0, 0, 0, 0)
                                            );
                                        }
                                        VbiosCoolingConfig::Active { sci_fan } => {
                                            if sci_fan {
                                                counts.1 += 1;
                                            } else {
                                                counts.2 += 1;
                                            }
                                            assert!(verified);
                                            assert!(!unrecognized_cooler_present);
                                            assert!(!unrecognized_policy_present);
                                            assert_ne!(active_cooler_mask, 0);
                                            assert_ne!(active_policy_mask, 0);
                                            assert_ne!(policy_target_cooler_mask, 0);
                                            assert_eq!(
                                                policy_target_cooler_mask & !active_cooler_mask,
                                                0
                                            );
                                            assert_eq!(
                                                active_sci_fan_cooler_mask & !active_cooler_mask,
                                                0
                                            );
                                            assert!(
                                                policy_target_cooler_mask.count_ones()
                                                    <= active_policy_mask.count_ones()
                                            );
                                            assert_eq!(
                                                sci_fan,
                                                (policy_target_cooler_mask
                                                    & active_sci_fan_cooler_mask)
                                                    != 0
                                            );
                                        }
                                        VbiosCoolingConfig::Unknown => counts.3 += 1,
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(counts, (1, 21, 19, 2007));
    }

    #[test]
    fn gv100_cooling_session_eligibility_and_teardown_ownership_matrix() {
        let (io, transport) = FanFbqIo::new_ready(0x200);
        let def = Gv100CoolingSession::new(&transport, &io).unwrap();
        assert_eq!(def.vbios(&transport, &io), VbiosCoolingConfig::Unknown);
        assert!(!def.is_confirmed_passive(&transport, &io));
        assert!(!def.has_active_sci_fan(&transport, &io));
        assert_eq!(
            session_tuple(&def, &transport, &io),
            (Some(PmuFanOwnership::NotLoaded), false, false, false)
        );

        let vbios_cases = [
            VbiosCoolingConfig::Unknown,
            VbiosCoolingConfig::ConfirmedPassive,
            VbiosCoolingConfig::Active { sci_fan: false },
            VbiosCoolingConfig::Active { sci_fan: true },
        ];
        let load_cases = [
            (PmuFanLoadReply::AckOk, PmuFanOwnership::Loaded),
            (PmuFanLoadReply::Rejected(0x56), PmuFanOwnership::NotLoaded),
            (
                PmuFanLoadReply::Uncertain(0x8000_0065),
                PmuFanOwnership::LoadUncertain,
            ),
        ];

        for vbios in vbios_cases {
            let summary = summary_for(vbios);
            let (io, transport, base) = new_configured_session(summary);
            assert_eq!(
                base.is_confirmed_passive(&transport, &io),
                vbios == VbiosCoolingConfig::ConfirmedPassive
            );
            assert_eq!(
                base.has_active_sci_fan(&transport, &io),
                vbios == VbiosCoolingConfig::Active { sci_fan: true }
            );
            assert_eq!(
                session_tuple(&base, &transport, &io),
                (
                    Some(PmuFanOwnership::NotLoaded),
                    false,
                    false,
                    vbios == VbiosCoolingConfig::ConfirmedPassive
                )
            );

            for (load_reply, expected_owner) in load_cases {
                let (io, mut transport, sess) = new_configured_session(summary);
                assert_eq!(
                    transport.fan_cooling_mut().record_load(load_reply),
                    expected_owner
                );
                let expected_confirmed = match vbios {
                    VbiosCoolingConfig::ConfirmedPassive => {
                        expected_owner == PmuFanOwnership::NotLoaded
                    }
                    VbiosCoolingConfig::Active { sci_fan: true } => {
                        expected_owner == PmuFanOwnership::Loaded
                    }
                    VbiosCoolingConfig::Unknown | VbiosCoolingConfig::Active { sci_fan: false } => {
                        false
                    }
                };
                assert_eq!(
                    session_tuple(&sess, &transport, &io),
                    (
                        Some(expected_owner),
                        expected_owner.is_held(),
                        expected_owner.is_held(),
                        expected_confirmed
                    )
                );

                // Duplicate Rejected load never clears an already Loaded or LoadUncertain session.
                let saved = *transport.fan_cooling();
                assert_eq!(
                    transport
                        .fan_cooling_mut()
                        .record_load(PmuFanLoadReply::Rejected(0x40)),
                    expected_owner
                );
                assert_eq!(sess.ownership(&transport, &io), Some(expected_owner));

                // Unload Rejected preserves ownership and returns Err(status).
                *transport.fan_cooling_mut() = saved;
                assert_eq!(
                    transport
                        .fan_cooling_mut()
                        .record_unload(PmuFanLoadReply::Rejected(0x40)),
                    Err(0x40)
                );
                assert_eq!(
                    session_tuple(&sess, &transport, &io),
                    (
                        Some(expected_owner),
                        expected_owner.is_held(),
                        expected_owner.is_held(),
                        expected_confirmed
                    )
                );

                // Unload Uncertain downgrades Loaded -> LoadUncertain (revoking confirmation)
                // while keeping NotLoaded at NotLoaded and LoadUncertain at LoadUncertain.
                *transport.fan_cooling_mut() = saved;
                assert_eq!(
                    transport
                        .fan_cooling_mut()
                        .record_unload(PmuFanLoadReply::Uncertain(0x8000_0065)),
                    Err(0x8000_0065)
                );
                let expected_after_unc = match expected_owner {
                    PmuFanOwnership::NotLoaded => PmuFanOwnership::NotLoaded,
                    PmuFanOwnership::Loaded | PmuFanOwnership::LoadUncertain => {
                        PmuFanOwnership::LoadUncertain
                    }
                };
                assert_eq!(
                    session_tuple(&sess, &transport, &io),
                    (
                        Some(expected_after_unc),
                        expected_after_unc.is_held(),
                        expected_after_unc.is_held(),
                        vbios == VbiosCoolingConfig::ConfirmedPassive
                            && !expected_after_unc.is_held()
                    )
                );

                // Confirmed AckOk unload clears ownership cleanly.
                *transport.fan_cooling_mut() = saved;
                assert_eq!(
                    transport
                        .fan_cooling_mut()
                        .record_unload(PmuFanLoadReply::AckOk),
                    Ok(())
                );
                assert_eq!(
                    session_tuple(&sess, &transport, &io),
                    (
                        Some(PmuFanOwnership::NotLoaded),
                        false,
                        false,
                        vbios == VbiosCoolingConfig::ConfirmedPassive
                    )
                );
            }
        }

        // End-to-end Quadro GV100: F1a cached-GPIO SCI resolution (reusing RoSciBar0Io) -> F1b
        // VBIOS summary -> real-transport FAN_LOAD timeout -> LoadUncertain -> full AckOk unload.
        let mut bar0 = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x438), Ok(0x59));
        let src = PwmSource::resolve_from_cached_gpio(
            &mut bar0,
            Some(CachedGpioPwmInput {
                pin: SCI_FAN_GPIO_PIN,
                out_hw_enum: 0,
                pin_enables: Some((1, 1)),
            }),
        );
        assert_eq!((bar0.sci_reads, bar0.other_reads, bar0.writes), (1, 0, 0));
        let summary = VbiosFanTableSummary {
            evidence: VbiosFanTableEvidence::Verified,
            active_cooler_mask: 0b01,
            unrecognized_cooler_present: false,
            active_policy_mask: 0b01,
            policy_target_cooler_mask: 0b01,
            unrecognized_policy_present: false,
            active_sci_fan_cooler_mask: u32::from(src.is_some_and(PwmSource::is_sci_fan)),
        };
        assert_eq!(
            VbiosCoolingConfig::from_summary(summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );

        let (mut fbq_io, mut transport, mut quadro) = new_configured_session(summary);
        fbq_io.timeout_checks = vec![pmu_fbq::TIMEOUT];
        assert!(!quadro.cooling_confirmed(&transport, &fbq_io));
        assert!(matches!(
            quadro.load_pmu_fan(&mut transport, &mut fbq_io),
            PmuFanLoadReply::Uncertain(_)
        ));
        assert_eq!(
            session_tuple(&quadro, &transport, &fbq_io),
            (Some(PmuFanOwnership::LoadUncertain), true, true, false)
        );

        fbq_io.queue_rpc_reply(0, 0);
        assert_eq!(quadro.unload_pmu_fan(&mut transport, &mut fbq_io), Ok(()));
        assert_eq!(fbq_io.published, [(0x12, 1, 1), (0x12, 1, 0)]);
        assert_eq!(
            session_tuple(&quadro, &transport, &fbq_io),
            (Some(PmuFanOwnership::NotLoaded), false, false, false)
        );
    }

    #[test]
    fn fan_session_shares_one_authoritative_state_per_device_generation() {
        let (mut io_a, mut a) = FanFbqIo::new_ready(0x200);
        let (mut io_b, mut b) = FanFbqIo::new_ready(0x200);
        io_b.device.gpu_id = 2;
        assert!(Gv100CoolingSession::new(&a, &io_b).is_none());
        assert!(Gv100CoolingSession::new(&b, &io_a).is_none());

        // Fresh handles A and B on the same GPU + generation + transport agree before and after A
        // loads, and constructing a third handle C after load never permits overrides.
        let mut handle_a = Gv100CoolingSession::new(&a, &io_a).unwrap();
        let mut handle_b = Gv100CoolingSession::new(&a, &io_a).unwrap();
        assert_eq!(
            session_tuple(&handle_a, &a, &io_a),
            (Some(PmuFanOwnership::NotLoaded), false, false, false)
        );
        assert_eq!(
            session_tuple(&handle_b, &a, &io_a),
            (Some(PmuFanOwnership::NotLoaded), false, false, false)
        );

        assert_eq!(
            handle_a.set_vbios(&mut a, &io_a, ACTIVE_SCI_SUMMARY),
            Ok(())
        );
        assert_eq!(
            handle_b.vbios(&a, &io_a),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        io_a.queue_rpc_reply(0, 0);
        assert_eq!(
            handle_a.load_pmu_fan(&mut a, &mut io_a),
            PmuFanLoadReply::AckOk
        );
        // Dropping a handle never issues a Drop RPC or releases ownership.
        assert!(!core::mem::needs_drop::<Gv100CoolingSession>());
        {
            let ephemeral = Gv100CoolingSession::new(&a, &io_a).unwrap();
            assert_eq!(
                session_tuple(&ephemeral, &a, &io_a),
                (Some(PmuFanOwnership::Loaded), true, true, true)
            );
        }
        let handle_c = Gv100CoolingSession::new(&a, &io_a).unwrap();
        assert_eq!(io_a.published, [(0x12, 1, 1)]);
        for h in [&handle_a, &handle_b, &handle_c] {
            assert_eq!(
                session_tuple(h, &a, &io_a),
                (Some(PmuFanOwnership::Loaded), true, true, true)
            );
        }

        // A genuine response is available on GPU B. Neither a foreign pair nor crossed halves
        // may query active cooling, lower override/unload bars, mutate state, or publish on B.
        io_b.queue_rpc_reply(0, 0);
        let rejected = pmu_fbq::INVALID_STATE.0;
        for (foreign_t, foreign_io) in [(&*b, &io_b), (&*b, &io_a), (&*a, &io_b)] {
            assert!(!handle_a.is_bound_to(foreign_t, foreign_io));
            assert_eq!(
                handle_a.vbios(foreign_t, foreign_io),
                VbiosCoolingConfig::Unknown
            );
            assert_eq!(
                session_tuple(&handle_a, foreign_t, foreign_io),
                (None, true, true, false)
            );
        }
        assert_eq!(
            handle_a.set_vbios(&mut b, &io_b, ACTIVE_SCI_SUMMARY),
            Err(rejected)
        );
        assert_eq!(handle_a.unload_pmu_fan(&mut b, &mut io_b), Err(rejected));
        assert_eq!(
            handle_a.load_pmu_fan(&mut b, &mut io_b),
            PmuFanLoadReply::Rejected(rejected)
        );
        assert_eq!(handle_a.unload_pmu_fan(&mut b, &mut io_a), Err(rejected));
        assert_eq!(handle_a.unload_pmu_fan(&mut a, &mut io_b), Err(rejected));
        assert_eq!((io_b.lpq_head, io_b.passes), (0, 0));
        assert!(io_b.published.is_empty());
        assert_eq!(io_a.published, [(0x12, 1, 1)]);
        assert_eq!(
            session_tuple(&handle_a, &a, &io_a),
            (Some(PmuFanOwnership::Loaded), true, true, true)
        );

        // Intervening VOLT RPC works freely between fan handles without locking out the queue.
        assert_eq!(execute_volt_rpc(&mut a, &mut io_a, false), Ok(NvStatus::OK));
        assert!(!a.has_failed());
        assert!(handle_a.cooling_confirmed(&a, &io_a));
        assert!(handle_b.cooling_confirmed(&a, &io_a));

        // Ambiguous unload through B immediately revokes confirmation for A, B, and C while
        // retaining unload obligation and direct-override bar.
        io_a.queue_rpc_reply(2, 0);
        assert_eq!(handle_b.unload_pmu_fan(&mut a, &mut io_a), Err(0x8000_0000));
        for h in [&handle_a, &handle_b, &handle_c] {
            assert_eq!(
                session_tuple(h, &a, &io_a),
                (Some(PmuFanOwnership::LoadUncertain), true, true, false)
            );
        }

        // Reload via A, then acknowledged unload via B: A cannot keep claiming active.
        io_a.queue_rpc_reply(0, 0);
        assert_eq!(
            handle_a.load_pmu_fan(&mut a, &mut io_a),
            PmuFanLoadReply::AckOk
        );
        assert!(handle_a.cooling_confirmed(&a, &io_a));
        assert!(handle_b.cooling_confirmed(&a, &io_a));
        io_a.queue_rpc_reply(0, 0);
        assert_eq!(handle_b.unload_pmu_fan(&mut a, &mut io_a), Ok(()));
        for h in [&handle_a, &handle_b, &handle_c] {
            assert_eq!(
                session_tuple(h, &a, &io_a),
                (Some(PmuFanOwnership::NotLoaded), false, false, false)
            );
        }
        assert_eq!(
            io_a.published,
            [
                (0x12, 1, 1),
                (0x0e, 4, 0),
                (0x12, 1, 0),
                (0x12, 1, 1),
                (0x12, 1, 0),
            ]
        );

        // Changed generation on GPU B (reused gpu_id + Transport storage): old handle fails
        // closed and cannot touch the new generation, while a fresh gen-2 handle starts clean.
        let mut gen1 = Gv100CoolingSession::new(&b, &io_b).unwrap();
        assert_eq!(gen1.set_vbios(&mut b, &io_b, ACTIVE_SCI_SUMMARY), Ok(()));
        assert_eq!(gen1.load_pmu_fan(&mut b, &mut io_b), PmuFanLoadReply::AckOk);
        assert!(gen1.cooling_confirmed(&b, &io_b));

        io_b.device.generation += 1;
        assert!(!gen1.is_bound_to(&b, &io_b));
        assert_eq!(gen1.vbios(&b, &io_b), VbiosCoolingConfig::Unknown);
        assert_eq!(session_tuple(&gen1, &b, &io_b), (None, true, true, false));
        assert_eq!(
            gen1.set_vbios(&mut b, &io_b, PASSIVE_SUMMARY),
            Err(rejected)
        );
        assert_eq!(gen1.unload_pmu_fan(&mut b, &mut io_b), Err(rejected));
        assert_eq!(
            gen1.load_pmu_fan(&mut b, &mut io_b),
            PmuFanLoadReply::Rejected(rejected)
        );
        assert_eq!(io_b.published, [(0x12, 1, 1)]);

        let mut gen2 = Gv100CoolingSession::new(&b, &io_b).unwrap();
        assert!(gen2.is_bound_to(&b, &io_b));
        assert_eq!(gen2.vbios(&b, &io_b), VbiosCoolingConfig::Unknown);
        assert_eq!(
            session_tuple(&gen2, &b, &io_b),
            (Some(PmuFanOwnership::NotLoaded), false, false, false)
        );
        assert_eq!(gen2.set_vbios(&mut b, &io_b, ACTIVE_SCI_SUMMARY), Ok(()));
        io_b.queue_rpc_reply(0, 0);
        assert_eq!(gen2.load_pmu_fan(&mut b, &mut io_b), PmuFanLoadReply::AckOk);
        assert_eq!(
            session_tuple(&gen2, &b, &io_b),
            (Some(PmuFanOwnership::Loaded), true, true, true)
        );
        // Stale gen-1 handle still cannot unload gen-2's live ownership.
        assert_eq!(gen1.unload_pmu_fan(&mut b, &mut io_b), Err(rejected));
        assert_eq!(
            session_tuple(&gen2, &b, &io_b),
            (Some(PmuFanOwnership::Loaded), true, true, true)
        );
        io_b.queue_rpc_reply(0, 0);
        assert_eq!(gen2.unload_pmu_fan(&mut b, &mut io_b), Ok(()));
        assert_eq!(
            session_tuple(&gen2, &b, &io_b),
            (Some(PmuFanOwnership::NotLoaded), false, false, false)
        );
    }

    #[test]
    fn transport_failure_or_unready_revokes_active_confirmation_only() {
        // Identity-only FanFbqIo (`core::ptr::eq` only): active confirmation must still depend on
        // `transport.is_ready() && !transport.has_failed()` while retaining ownership, override
        // bar, and unload obligation. Ordinary VOLT success/timeout and passive cooling stay ok.
        for volt_timeout in [false, true] {
            for mark_failed in [false, true] {
                let (mut io, mut transport, mut active) =
                    new_configured_session(ACTIVE_SCI_SUMMARY);
                io.queue_rpc_reply(0, 0);
                assert_eq!(
                    active.load_pmu_fan(&mut transport, &mut io),
                    PmuFanLoadReply::AckOk
                );
                assert_eq!(
                    session_tuple(&active, &transport, &io),
                    (Some(PmuFanOwnership::Loaded), true, true, true)
                );

                let expected_volt = if volt_timeout {
                    Ok(pmu_fbq::TIMEOUT)
                } else {
                    Ok(NvStatus::OK)
                };
                assert_eq!(
                    execute_volt_rpc(&mut transport, &mut io, volt_timeout),
                    expected_volt
                );
                assert!(!transport.has_failed());
                assert!(transport.is_ready());
                assert_eq!(
                    session_tuple(&active, &transport, &io),
                    (Some(PmuFanOwnership::Loaded), true, true, true)
                );

                if mark_failed {
                    transport.mark_failed();
                    assert!(transport.has_failed());
                    assert_eq!(
                        execute_volt_rpc(&mut transport, &mut io, false),
                        Err(pmu_fbq::INVALID_STATE)
                    );
                    let peer = Gv100CoolingSession::new(&transport, &io).unwrap();
                    for h in [&active, &peer] {
                        assert!(h.is_bound_to(&transport, &io));
                        assert_eq!(
                            session_tuple(h, &transport, &io),
                            (Some(PmuFanOwnership::Loaded), true, true, false)
                        );
                    }
                    assert_eq!(
                        active.unload_pmu_fan(&mut transport, &mut io),
                        Err(pmu_fbq::INVALID_STATE.0)
                    );
                    assert_eq!(
                        session_tuple(&active, &transport, &io),
                        (Some(PmuFanOwnership::Loaded), true, true, false)
                    );
                    assert_eq!(io.published, [(0x12, 1, 1), (0x0e, 4, 0)]);
                } else {
                    io.queue_rpc_reply(0, 0);
                    assert_eq!(active.unload_pmu_fan(&mut transport, &mut io), Ok(()));
                    assert_eq!(
                        session_tuple(&active, &transport, &io),
                        (Some(PmuFanOwnership::NotLoaded), false, false, false)
                    );
                    assert_eq!(io.published, [(0x12, 1, 1), (0x0e, 4, 0), (0x12, 1, 0)]);
                }
            }
        }

        // Transport becoming unready (`shut_down()`) revokes active confirmation while retaining
        // ownership, unload obligation, and direct-override bar.
        let (mut io, mut transport, mut active) = new_configured_session(ACTIVE_SCI_SUMMARY);
        io.queue_rpc_reply(0, 0);
        assert_eq!(
            active.load_pmu_fan(&mut transport, &mut io),
            PmuFanLoadReply::AckOk
        );
        assert!(active.cooling_confirmed(&transport, &io));
        transport.shut_down();
        assert!(!transport.is_ready());
        assert!(!transport.has_failed());
        assert_eq!(
            session_tuple(&active, &transport, &io),
            (Some(PmuFanOwnership::Loaded), true, true, false)
        );
        assert_eq!(
            active.unload_pmu_fan(&mut transport, &mut io),
            Err(pmu_fbq::NOT_READY.0)
        );
        assert_eq!(
            session_tuple(&active, &transport, &io),
            (Some(PmuFanOwnership::Loaded), true, true, false)
        );
        assert_eq!(io.published, [(0x12, 1, 1)]);

        // Confirmed passive boards stay authorized across VOLT success/timeout, mark_failed(),
        // and shut_down(), as long as no PMU fan ownership is held.
        for volt_timeout in [false, true] {
            let (mut io, mut transport, passive) = new_configured_session(PASSIVE_SUMMARY);
            assert_eq!(
                session_tuple(&passive, &transport, &io),
                (Some(PmuFanOwnership::NotLoaded), false, false, true)
            );
            let expected_volt = if volt_timeout {
                Ok(pmu_fbq::TIMEOUT)
            } else {
                Ok(NvStatus::OK)
            };
            assert_eq!(
                execute_volt_rpc(&mut transport, &mut io, volt_timeout),
                expected_volt
            );
            assert_eq!(
                session_tuple(&passive, &transport, &io),
                (Some(PmuFanOwnership::NotLoaded), false, false, true)
            );
            transport.mark_failed();
            assert_eq!(
                session_tuple(&passive, &transport, &io),
                (Some(PmuFanOwnership::NotLoaded), false, false, true)
            );
            transport.shut_down();
            assert_eq!(
                session_tuple(&passive, &transport, &io),
                (Some(PmuFanOwnership::NotLoaded), false, false, true)
            );
            assert_eq!(io.published, [(0x0e, 4, 0)]);
        }

        // Fresh unready transport (never initialized): passive authorizes; active rejects load.
        let (mut io, mut unready, mut passive) = new_configured_session(PASSIVE_SUMMARY);
        unready.shut_down();
        assert!(!unready.is_ready() && !unready.has_failed());
        assert_eq!(
            session_tuple(&passive, &unready, &io),
            (Some(PmuFanOwnership::NotLoaded), false, false, true)
        );
        assert_eq!(
            passive.set_vbios(&mut unready, &io, ACTIVE_SCI_SUMMARY),
            Ok(())
        );
        assert_eq!(
            passive.load_pmu_fan(&mut unready, &mut io),
            PmuFanLoadReply::Rejected(pmu_fbq::NOT_READY.0)
        );
        assert_eq!(
            session_tuple(&passive, &unready, &io),
            (Some(PmuFanOwnership::NotLoaded), false, false, false)
        );
        assert!(io.published.is_empty());
    }

    #[test]
    fn reclassification_invalidates_stale_ack_and_preserves_unresolved_ownership() {
        // Complete 3x3 duplicate-load transition table over starting ownership.
        let starts = [
            (PmuFanLoadReply::Rejected(0x56), PmuFanOwnership::NotLoaded),
            (PmuFanLoadReply::AckOk, PmuFanOwnership::Loaded),
            (
                PmuFanLoadReply::Uncertain(0x8000_0065),
                PmuFanOwnership::LoadUncertain,
            ),
        ];
        for (init_reply, init_owner) in starts {
            for (second_reply, expected) in [
                (PmuFanLoadReply::AckOk, PmuFanOwnership::Loaded),
                (PmuFanLoadReply::Rejected(0x40), init_owner),
                (
                    PmuFanLoadReply::Uncertain(0x8000_0040),
                    PmuFanOwnership::LoadUncertain,
                ),
            ] {
                let (io, mut transport, sess) = new_configured_session(ACTIVE_SCI_SUMMARY);
                assert_eq!(
                    transport.fan_cooling_mut().record_load(init_reply),
                    init_owner
                );
                assert_eq!(
                    transport.fan_cooling_mut().record_load(second_reply),
                    expected
                );
                assert_eq!(
                    session_tuple(&sess, &transport, &io),
                    (
                        Some(expected),
                        expected.is_held(),
                        expected.is_held(),
                        expected == PmuFanOwnership::Loaded
                    )
                );
            }
        }

        // 1. Non-SCI -> SCI under existing AckOk must NOT authorize cooling until fresh AckOk.
        let (io, mut transport, mut non_sci_to_sci) =
            new_configured_session(ACTIVE_NON_SCI_SUMMARY);
        assert_eq!(
            transport
                .fan_cooling_mut()
                .record_load(PmuFanLoadReply::AckOk),
            PmuFanOwnership::Loaded
        );
        assert!(!non_sci_to_sci.cooling_confirmed(&transport, &io));
        assert_eq!(
            non_sci_to_sci.set_vbios(&mut transport, &io, ACTIVE_SCI_SUMMARY),
            Ok(())
        );
        assert_eq!(
            session_tuple(&non_sci_to_sci, &transport, &io),
            (Some(PmuFanOwnership::LoadUncertain), true, true, false)
        );
        assert_eq!(
            transport
                .fan_cooling_mut()
                .record_load(PmuFanLoadReply::AckOk),
            PmuFanOwnership::Loaded
        );
        assert!(non_sci_to_sci.cooling_confirmed(&transport, &io));

        // 2. A completed load stays current across a no-op configuration update.
        //    SCI -> Unknown -> SCI (including via a peer handle) requires a fresh AckOk.
        let (mut io, mut transport, mut bounce) = new_configured_session(ACTIVE_SCI_SUMMARY);
        let mut peer = Gv100CoolingSession::new(&transport, &io).unwrap();
        io.queue_rpc_reply(0, 0);
        assert_eq!(
            bounce.load_pmu_fan(&mut transport, &mut io),
            PmuFanLoadReply::AckOk
        );
        assert!(bounce.cooling_confirmed(&transport, &io));
        assert_eq!(
            peer.set_vbios(&mut transport, &io, ACTIVE_SCI_SUMMARY),
            Ok(())
        );
        assert_eq!(
            session_tuple(&bounce, &transport, &io),
            (Some(PmuFanOwnership::Loaded), true, true, true)
        );

        for summary in [VbiosFanTableSummary::default(), ACTIVE_SCI_SUMMARY] {
            assert_eq!(peer.set_vbios(&mut transport, &io, summary), Ok(()));
            assert_eq!(
                session_tuple(&bounce, &transport, &io),
                (Some(PmuFanOwnership::LoadUncertain), true, true, false)
            );
            assert_eq!(
                session_tuple(&peer, &transport, &io),
                (Some(PmuFanOwnership::LoadUncertain), true, true, false)
            );
        }
        io.queue_rpc_reply(0, 0);
        assert_eq!(
            bounce.load_pmu_fan(&mut transport, &mut io),
            PmuFanLoadReply::AckOk
        );
        assert!(bounce.cooling_confirmed(&transport, &io));
        assert!(peer.cooling_confirmed(&transport, &io));

        // 3. Exhaustive reclassification matrix from any held state: any change downgrades
        //    Loaded -> LoadUncertain, preserves unload obligation & direct-override bar, and
        //    requires confirmed AckOk unload before releasing ownership or certifying passive.
        let all_vbios = [
            VbiosCoolingConfig::Unknown,
            VbiosCoolingConfig::ConfirmedPassive,
            VbiosCoolingConfig::Active { sci_fan: false },
            VbiosCoolingConfig::Active { sci_fan: true },
        ];
        for start_vbios in all_vbios {
            for (load_reply, held_owner) in [
                (PmuFanLoadReply::AckOk, PmuFanOwnership::Loaded),
                (
                    PmuFanLoadReply::Uncertain(0x8000_0065),
                    PmuFanOwnership::LoadUncertain,
                ),
            ] {
                for next_vbios in all_vbios {
                    let (io, mut transport, mut sess) =
                        new_configured_session(summary_for(start_vbios));
                    assert_eq!(
                        transport.fan_cooling_mut().record_load(load_reply),
                        held_owner
                    );
                    assert_eq!(
                        sess.set_vbios(&mut transport, &io, summary_for(next_vbios)),
                        Ok(())
                    );
                    let expected_owner = if next_vbios == start_vbios {
                        held_owner
                    } else {
                        PmuFanOwnership::LoadUncertain
                    };
                    assert_eq!(
                        session_tuple(&sess, &transport, &io),
                        (
                            Some(expected_owner),
                            true,
                            true,
                            next_vbios == VbiosCoolingConfig::Active { sci_fan: true }
                                && expected_owner == PmuFanOwnership::Loaded
                        )
                    );

                    // Failed / ambiguous unload keeps both unload obligation and direct-override bar.
                    assert_eq!(
                        transport
                            .fan_cooling_mut()
                            .record_unload(PmuFanLoadReply::Rejected(0x56)),
                        Err(0x56)
                    );
                    assert!(sess.requires_unload(&transport, &io));
                    assert!(sess.bars_direct_override(&transport, &io));
                    assert_eq!(
                        transport
                            .fan_cooling_mut()
                            .record_unload(PmuFanLoadReply::Uncertain(0x8000_0065)),
                        Err(0x8000_0065)
                    );
                    assert_eq!(
                        session_tuple(&sess, &transport, &io),
                        (Some(PmuFanOwnership::LoadUncertain), true, true, false)
                    );

                    // Only confirmed AckOk unload releases ownership and lifts direct-override bar.
                    assert_eq!(
                        transport
                            .fan_cooling_mut()
                            .record_unload(PmuFanLoadReply::AckOk),
                        Ok(())
                    );
                    assert_eq!(
                        session_tuple(&sess, &transport, &io),
                        (
                            Some(PmuFanOwnership::NotLoaded),
                            false,
                            false,
                            next_vbios == VbiosCoolingConfig::ConfirmedPassive
                        )
                    );
                }
            }
        }
    }
}
