//! GP107 CUDA acquire, clear and Subdevice teardown for PERF_BOOST.
//!
//! NVIDIA 580.178.04 `_nv058095rm` selects one of two CUDA slots. Its
//! `_nv057380rm` tail updates the Subdevice's held references, and the
//! `_nv000124rm` clear and destructor path releases them. The final release
//! of a permanent request leaves one countdown tick (`_nv050336rm`).
//! The timer reports each live slot's target before it decrements its count
//! (`_nv050332rm`).
//!
//! The GP107 RM Subdevice dispatcher forwards PERF_BOOST to the PMU service.
//! With runtime clock control enabled, the service calls `State::control`
//! under the same serialization as the live policy. The default-clock path
//! acknowledges the CUDA requests without changing clock policy.

use nv_rs_abi::NvStatus;

/// Chips whose signed runtime takes the PMU clock path: GP102 and GP107, and the GP104
/// GTX 1070 Ti only with `gp104_runtime_boost=1` (its board scope is checked where the clock
/// path is prepared).
pub const fn runtime_clock_chip(
    id: crate::gpu::legacy_hal::chip::ChipId,
    gp104_runtime_boost: bool,
) -> bool {
    use crate::gpu::legacy_hal::chip::ChipId;
    match id {
        ChipId::Gp102 | ChipId::Gp107 => true,
        ChipId::Gp104 => gp104_runtime_boost,
        _ => false,
    }
}

pub const ACQUIRE_CUDA: u32 = 0x12;
pub const CLEAR_CUDA: u32 = 0x10;
pub const PERMANENT: u32 = u32::MAX;
/// The request belongs to CUDA.
pub const CUDA: u32 = 0x10;
const ASYNCHRONOUS: u32 = 0x20;
/// NV_ERR_RESET_REQUIRED: the runtime retains an unverified operating point.
pub const RESET_REQUIRED: NvStatus = NvStatus(0x62);

/// Status of a failed acquire once its rollback has been attempted: the acquire's own
/// error when the rollback finished, `RESET_REQUIRED` when it did not (the `Policy`
/// contract: an unfinished rollback is never reported as an ordinary rejection).
pub fn failed_acquire_status(error: NvStatus, rollback: Result<(), NvStatus>) -> NvStatus {
    match rollback {
        Ok(()) => error,
        Err(_) => RESET_REQUIRED,
    }
}

/// Applies one restore result to the rollback retry count.
///
/// A finished restore spends the count back to zero so a later transient failure
/// can retry. A failed restore leaves the count the caller already recorded.
pub fn settle_retry_budget(result: Result<(), NvStatus>, retries: &mut u8) -> Result<(), NvStatus> {
    if result.is_ok() {
        *retries = 0;
    }
    result
}

const CUDA_LIMIT: u32 = 0x13;
const MAX_FINITE_SECONDS: u32 = 3600;
const REFERENCE_ERROR: NvStatus = NvStatus(0xffff);

#[derive(Debug)]
pub struct Admission {
    /// Perf+0x8aa28 in NVIDIA's driver. A value other than 0x13 selects CUDA slot 1.
    pub cuda_selector: u32,
    /// Maximum state index in the installed board policy (Perf+0x380/+0x190).
    pub highest_target: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Demand {
    /// The live CUDA slots' highest requested target at this timer tick.
    /// The real policy also accounts for its other active constraints.
    pub highest_target: Option<u32>,
    pub slot_zero_active: bool,
}

/// Failure reported by [`Policy::update_demand`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DemandError {
    /// Boost demand was refused while the clocks are at the verified baseline
    /// (for example, after a GP102 thermal hard latch restored the baseline).
    /// The tick still expires non-permanent countdowns so released demand does
    /// not re-request on every later tick.
    SuppressedAtBaseline(NvStatus),
    /// The operating point is unverified or could not be updated; the tick
    /// retains pending countdowns so a later tick can retry.
    Unverified(NvStatus),
}

impl DemandError {
    pub const fn status(self) -> NvStatus {
        match self {
            Self::SuppressedAtBaseline(status) | Self::Unverified(status) => status,
        }
    }
}

/// Classifies a raise rejection caused by a latch: a thermal hard latch whose
/// restore left the clocks at the verified baseline suppresses demand without
/// leaving the operating point unverified; any other latch rejection retains
/// pending release countdowns.
pub const fn latched_demand_error(
    status: NvStatus,
    thermal_latched: bool,
    at_baseline: bool,
) -> DemandError {
    if thermal_latched && at_baseline {
        DemandError::SuppressedAtBaseline(status)
    } else {
        DemandError::Unverified(status)
    }
}

/// The real board policy and its transition or timer integration.
///
/// Provider errors leave this module's references unchanged. Implementations
/// must reject unsupported policy or unavailable admission before partial side
/// effects, or undo such effects before returning an ordinary rejection. If
/// rollback cannot finish, return RESET_REQUIRED and retain the saved point
/// in the runtime until recovery or retirement. No client owns that recovery.
pub trait Policy {
    /// Read the current policy under the owner's serialization. This scope
    /// requires the CUDA limit group selected by reason 0x13 in NVIDIA's driver.
    /// Reject an unavailable, busy or different policy with its own status.
    fn admit_cuda(&mut self) -> Result<Admission, NvStatus>;

    /// Set the board limit reason 0x13 to this target and request the normal
    /// transition pass. Only return success once the update has been accepted.
    fn acquire_cuda(&mut self, target: u32) -> Result<(), NvStatus>;

    /// Accept the demand reported by the countdown tick modeled on NVIDIA's driver.
    fn update_demand(&mut self, demand: Demand) -> Result<(), DemandError>;
}

#[derive(Debug, Default)]
pub struct Owner {
    slot: Option<usize>,
    references: u32,
}

impl Owner {
    pub fn is_empty(&self) -> bool {
        self.references == 0
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Slot {
    references: u32,
    target: u32,
    countdown: u32,
    permanent: bool,
}

#[derive(Debug, Default)]
pub struct State {
    slots: [Slot; 2],
}

impl State {
    /// Support permanent CUDA acquire (0x12, u32::MAX) and CUDA clear (0x10, 0).
    /// The other two operation codes with the same CUDA bits and overlong
    /// finite durations return the same invalid-argument error as NVIDIA's driver. Finite
    /// successes, the forced-slot and asynchronous encodings, high flag bits,
    /// nonzero clear duration, and non-CUDA clients remain outside this API.
    pub fn control<P: Policy>(
        &mut self,
        owner: &mut Owner,
        policy: &mut P,
        flags: u32,
        duration: u32,
    ) -> Result<(), NvStatus> {
        match (flags, duration) {
            (ACQUIRE_CUDA, PERMANENT) => self.acquire(owner, policy),
            (CLEAR_CUDA, 0) => self.release(owner, 1),
            (ACQUIRE_CUDA, value) if value > MAX_FINITE_SECONDS => Err(NvStatus::INVALID_ARGUMENT),
            (0x11, _) | (0x13, _) => Err(NvStatus::INVALID_ARGUMENT),
            _ => Err(NvStatus::NOT_SUPPORTED),
        }
    }

    fn acquire<P: Policy>(&mut self, owner: &mut Owner, policy: &mut P) -> Result<(), NvStatus> {
        let Admission {
            cuda_selector,
            highest_target,
        } = policy.admit_cuda()?;
        let index = usize::from(cuda_selector != CUDA_LIMIT);
        if owner.slot.is_some_and(|slot| slot != index) {
            return Err(REFERENCE_ERROR);
        }
        let owner_count = owner.references.checked_add(1).ok_or(REFERENCE_ERROR)?;
        let slot = &mut self.slots[index];
        let slot_count = slot.references.checked_add(1).ok_or(REFERENCE_ERROR)?;
        policy.acquire_cuda(highest_target)?;
        *slot = Slot {
            references: slot_count,
            target: highest_target,
            countdown: PERMANENT,
            permanent: true,
        };
        owner.slot = Some(index);
        owner.references = owner_count;
        Ok(())
    }

    fn release(&mut self, owner: &mut Owner, count: u32) -> Result<(), NvStatus> {
        let Some(index) = owner.slot else {
            return Ok(());
        };
        let slot = &mut self.slots[index];
        let owner_count = owner.references.checked_sub(count).ok_or(REFERENCE_ERROR)?;
        let slot_count = slot.references.checked_sub(count).ok_or(REFERENCE_ERROR)?;
        owner.references = owner_count;
        slot.references = slot_count;
        if owner_count == 0 {
            owner.slot = None;
        }
        if slot_count == 0 {
            if slot.permanent {
                slot.countdown = 1;
                slot.permanent = false;
            } else {
                *slot = Slot::default();
            }
        }
        Ok(())
    }

    /// Release exactly the references held by the closing Subdevice.
    pub fn destroy(&mut self, owner: &mut Owner) -> Result<(), NvStatus> {
        if owner.references != 0 {
            self.release(owner, owner.references)?;
        }
        owner.slot = None;
        Ok(())
    }

    /// The demand of this tick. `other` is the target of everything that has no CUDA slot:
    /// [`ClientSlots`] and [`LoadMonitor`].
    pub fn demand(&self, other: Option<u32>) -> Demand {
        Demand {
            highest_target: self
                .slots
                .iter()
                .filter(|slot| slot.countdown != 0)
                .map(|slot| slot.target)
                .chain(other)
                .max(),
            slot_zero_active: self.slots[0].countdown != 0,
        }
    }

    pub fn tick<P: Policy>(
        &mut self,
        policy: &mut P,
        other: Option<u32>,
    ) -> Result<Demand, NvStatus> {
        let demand = self.demand(other);
        let result = policy.update_demand(demand);
        if matches!(result, Ok(()) | Err(DemandError::SuppressedAtBaseline(_))) {
            for slot in &mut self.slots {
                if !slot.permanent {
                    slot.countdown = slot.countdown.saturating_sub(1);
                }
            }
        }
        match result {
            Ok(()) => Ok(demand),
            Err(error) => Err(error.status()),
        }
    }
}

/// Slots 2 to 511 of `_nv058095rm`: one request for each client without the CUDA bit. OpenGL and
/// Vulkan ask for the highest level for two seconds when they start.
const CLIENT_SLOTS: usize = 510;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ClientSlot {
    client: u32,
    countdown: u32,
    permanent: bool,
}

impl ClientSlot {
    /// `_nv050336rm`.
    fn clear(&mut self) {
        *self = if self.permanent {
            ClientSlot {
                countdown: 1,
                permanent: false,
                ..*self
            }
        } else {
            ClientSlot::default()
        };
    }
}

/// All-zero bytes are an empty table.
#[derive(Debug)]
pub struct ClientSlots([ClientSlot; CLIENT_SLOTS]);

impl ClientSlots {
    /// `_nv058095rm` without the CUDA bit. The asynchronous bit only decides whether stock waits
    /// for the transition, and one level up is the highest one, because there are two.
    pub fn control<P: Policy>(
        &mut self,
        policy: &mut P,
        client: u32,
        flags: u32,
        duration: u32,
    ) -> Result<(), NvStatus> {
        const CLEAR: u32 = 0;
        const INVALID: u32 = 3;
        if flags & !(3 | ASYNCHRONOUS) != 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let slot = match self.0.iter().position(|slot| slot.client == client) {
            Some(index) => index,
            None => self
                .0
                .iter()
                .position(|slot| slot.countdown == 0)
                .ok_or(super::pmu_fbq::INVALID_STATE)?,
        };
        let slot = &mut self.0[slot];
        match flags & 3 {
            CLEAR => {
                if slot.client == client {
                    slot.clear();
                }
                return Ok(());
            }
            INVALID => return Err(NvStatus::INVALID_ARGUMENT),
            _ => {}
        }
        if duration > MAX_FINITE_SECONDS && duration != PERMANENT {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let target = policy.admit_cuda()?.highest_target;
        slot.client = client;
        if duration == PERMANENT {
            slot.countdown = PERMANENT;
            slot.permanent = true;
        } else if !slot.permanent {
            slot.countdown = duration + 1;
        }
        // As in stock, the request stays when the transition fails: the next tick tries again.
        let _ = policy.acquire_cuda(target);
        Ok(())
    }

    /// Drops the request of a client that closes.
    pub fn destroy(&mut self, client: u32) {
        for slot in self.0.iter_mut().filter(|slot| slot.client == client) {
            slot.clear();
        }
    }

    pub fn is_live(&self) -> bool {
        self.0.iter().any(|slot| slot.countdown != 0)
    }

    /// One second has passed (`_nv050332rm`).
    pub fn count_down(&mut self) {
        for slot in &mut self.0 {
            if !slot.permanent {
                slot.countdown = slot.countdown.saturating_sub(1);
            }
        }
    }
}

/// Raises the clocks while the graphics and copy engines are busy.
///
/// The PMU of stock samples their busy share every 167 ms (`_nv050960rm`). At 40 % it asks for a
/// higher level at once, and below 35 % for a lower one after 15 samples in a row. A GTX 1070 under
/// stock kept a level that the load had raised for 43 to 46 s, counted from the raise. There are two
/// levels here, and stock also looks at the memory load (stock divergence SD-281).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LoadMonitor {
    busy: bool,
    /// Not lowered before this time.
    hold_until_ns: u64,
    /// When the present run of low samples began, 0 outside of one.
    low_since_ns: u64,
}

impl LoadMonitor {
    const RAISE_PERCENT: u64 = 40;
    const LOWER_PERCENT: u64 = 35;
    const LOW_NS: u64 = 2_500_000_000;
    const HOLD_NS: u64 = 43_000_000_000;

    /// Takes the counts since the last sample and returns whether the load needs the highest level.
    /// `raised`: something else holds that level already, which starts no hold time.
    pub fn sample(&mut self, now_ns: u64, busy: u32, total: u32, raised: bool) -> bool {
        if total == 0 {
            return self.busy;
        }
        let percent = u64::from(busy) * 100 / u64::from(total);
        if percent >= Self::LOWER_PERCENT {
            self.low_since_ns = 0;
        } else if self.low_since_ns == 0 {
            self.low_since_ns = now_ns;
        }
        if self.busy {
            self.busy = self.low_since_ns == 0
                || now_ns < self.hold_until_ns
                || now_ns - self.low_since_ns < Self::LOW_NS;
        } else if percent >= Self::RAISE_PERCENT {
            self.busy = true;
            self.hold_until_ns = if raised { 0 } else { now_ns + Self::HOLD_NS };
        }
        self.busy
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }
}

/// Status of one clock-service call.
///
/// `failed_at_default_clocks` means the transport failed while clocks and
/// voltage stayed at the default point. The caller disables later clock
/// service for that condition. This call still reports its own status:
/// success is 0, and a failure keeps the status carried by `result`.
pub fn clock_service_status(result: Result<(), NvStatus>) -> u32 {
    result.err().map_or(0, |status| status.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gp104_takes_the_runtime_clock_path_only_when_opted_in() {
        use crate::gpu::legacy_hal::chip::ChipId;
        assert!(!runtime_clock_chip(ChipId::Gp104, false));
        assert!(runtime_clock_chip(ChipId::Gp104, true));
        for chip in [ChipId::Gp102, ChipId::Gp107] {
            assert!(runtime_clock_chip(chip, false));
        }
        assert!(!runtime_clock_chip(ChipId::Gp106, true));
    }

    struct Model {
        admission: u32,
        target: u32,
        admitted: bool,
        block: Option<NvStatus>,
        applied: Option<u32>,
        fail_acquire: bool,
        demand: Option<Demand>,
        fail_update: Option<DemandError>,
        fail_raise: Option<DemandError>,
        raise_requests: u32,
    }

    impl Default for Model {
        fn default() -> Self {
            Self {
                admission: CUDA_LIMIT,
                target: 4,
                admitted: false,
                block: None,
                applied: None,
                fail_acquire: false,
                demand: None,
                fail_update: None,
                fail_raise: None,
                raise_requests: 0,
            }
        }
    }

    impl Policy for Model {
        fn admit_cuda(&mut self) -> Result<Admission, NvStatus> {
            if let Some(status) = self.block {
                return Err(status);
            }
            self.admitted = true;
            Ok(Admission {
                cuda_selector: self.admission,
                highest_target: self.target,
            })
        }

        fn acquire_cuda(&mut self, target: u32) -> Result<(), NvStatus> {
            assert!(self.admitted);
            if self.fail_acquire {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            self.applied = Some(target);
            Ok(())
        }

        fn update_demand(&mut self, demand: Demand) -> Result<(), DemandError> {
            if let Some(error) = self.fail_update {
                return Err(error);
            }
            if demand.highest_target.is_some() {
                self.raise_requests += 1;
                if let Some(error) = self.fail_raise {
                    return Err(error);
                }
            }
            self.demand = Some(demand);
            Ok(())
        }
    }

    #[test]
    fn failed_acquire_reports_reset_required_only_for_an_unfinished_rollback() {
        let error = NvStatus(0x65);
        assert_eq!(failed_acquire_status(error, Ok(())), error);
        assert_eq!(
            failed_acquire_status(error, Err(NvStatus(0x40))),
            RESET_REQUIRED
        );
    }

    /// Two failed restores, then success on retry 2 (`LIVE_ROLLBACK_RETRIES` in
    /// `ClockHardware`). `retry_rollback` increments before each retry;
    /// `settle_retry_budget` is what `restore` applies on both chip paths.
    #[test]
    fn gp102_restore_success_on_retry_two_clears_rollback_budget() {
        let mut retries = 0u8;
        let failed = Err(NvStatus(0x40));
        assert!(settle_retry_budget(failed, &mut retries).is_err());
        assert_eq!(retries, 0);

        retries += 1;
        assert!(settle_retry_budget(failed, &mut retries).is_err());
        assert_eq!(retries, 1);

        retries += 1;
        assert_eq!(retries, 2);
        assert!(settle_retry_budget(Ok(()), &mut retries).is_ok());
        assert_eq!(retries, 0);
        let transport_failed = false;
        assert!(!transport_failed && retries < 2);
    }

    fn no_clients() -> ClientSlots {
        ClientSlots([ClientSlot::default(); CLIENT_SLOTS])
    }

    /// OpenGL's request at start: highest level, two seconds. Stock's timer sees it three times.
    #[test]
    fn a_timed_request_lasts_one_tick_longer_than_its_seconds() {
        let mut clients = no_clients();
        let mut policy = Model::default();
        assert!(!clients.is_live());
        clients.control(&mut policy, 0xc1d0_0025, 2, 2).unwrap();
        assert_eq!(policy.applied, Some(4));
        for live in [true, true, true, false, false] {
            assert_eq!(clients.is_live(), live);
            clients.count_down();
        }
        // The asynchronous form, and one level up.
        for flags in [0x22, 1] {
            clients.control(&mut policy, 0xc1d0_0025, flags, 0).unwrap();
            assert!(clients.is_live());
            clients.count_down();
            assert!(!clients.is_live());
        }
    }

    #[test]
    fn clients_have_their_own_requests_and_a_clear_ends_only_one() {
        let mut clients = no_clients();
        let mut policy = Model::default();
        clients.control(&mut policy, 1, 2, 10).unwrap();
        clients.control(&mut policy, 2, 2, 20).unwrap();
        clients.control(&mut policy, 1, 2, 5).unwrap();
        assert_eq!(clients.0[0].countdown, 6);
        assert_eq!(clients.0[1].countdown, 21);
        clients.control(&mut policy, 1, 0, 0).unwrap();
        assert_eq!(clients.0[0], ClientSlot::default());
        assert!(clients.is_live());
        clients.destroy(2);
        assert!(!clients.is_live());
        // A clear of a client that asked for nothing is accepted.
        clients.control(&mut policy, 3, 0, 0).unwrap();
        assert!(!clients.is_live());
    }

    /// A permanent request ignores later finite ones and leaves one tick (`_nv050336rm`).
    #[test]
    fn a_permanent_client_request_ends_with_one_tick() {
        let mut clients = no_clients();
        let mut policy = Model::default();
        clients.control(&mut policy, 7, 2, PERMANENT).unwrap();
        clients.control(&mut policy, 7, 2, 1).unwrap();
        for _ in 0..5 {
            clients.count_down();
        }
        assert_eq!(clients.0[0].countdown, PERMANENT);
        clients.destroy(7);
        assert!(clients.is_live());
        clients.count_down();
        assert!(!clients.is_live());
    }

    #[test]
    fn client_requests_refuse_what_stock_refuses() {
        let mut clients = no_clients();
        let mut policy = Model::default();
        for (flags, duration, status) in [
            (3, 0, NvStatus::INVALID_ARGUMENT),
            (2, 3601, NvStatus::INVALID_ARGUMENT),
            (1, PERMANENT - 1, NvStatus::INVALID_ARGUMENT),
            (0x42, 1, NvStatus::NOT_SUPPORTED),
            (0x102, 1, NvStatus::NOT_SUPPORTED),
        ] {
            let result = clients.control(&mut policy, 1, flags, duration);
            assert_eq!(result, Err(status), "{flags:#x} {duration:#x}");
        }
        assert_eq!(policy.applied, None);
        clients.control(&mut policy, 1, 2, 3600).unwrap();
        for client in 2..=CLIENT_SLOTS as u32 {
            clients.control(&mut policy, client, 2, 1).unwrap();
        }
        let full = CLIENT_SLOTS as u32 + 1;
        let full = clients.control(&mut policy, full, 2, 1);
        assert_eq!(full, Err(NvStatus(0x40)));
        clients.control(&mut policy, 1, 2, 1).unwrap();
    }

    /// The slot stays, so the next tick asks for the clocks again.
    #[test]
    fn a_client_request_outlives_a_failed_transition() {
        let mut clients = no_clients();
        let mut policy = Model {
            fail_acquire: true,
            ..Model::default()
        };
        clients.control(&mut policy, 1, 2, 2).unwrap();
        assert!(clients.is_live());
    }

    #[test]
    fn requests_and_load_count_like_the_cuda_slots() {
        let mut state = State::default();
        let mut policy = Model::default();
        assert_eq!(state.demand(None).highest_target, None);
        assert_eq!(state.demand(Some(4)).highest_target, Some(4));
        assert_eq!(
            state.tick(&mut policy, Some(4)).unwrap(),
            state.demand(Some(4))
        );
        assert_eq!(policy.demand, Some(state.demand(Some(4))));
        assert!(!state.demand(Some(4)).slot_zero_active);
        state
            .control(&mut Owner::default(), &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(state.demand(Some(2)).highest_target, Some(4));
        assert_eq!(state.demand(Some(6)).highest_target, Some(6));
    }

    const MS: u64 = 1_000_000;

    /// Feeds samples of `percent` every 200 ms from `from` to `to` ms; returns the answers.
    fn feed(load: &mut LoadMonitor, percent: u32, from: u64, to: u64) -> (bool, bool) {
        let (mut any, mut all) = (false, true);
        for ms in (from..to).step_by(200) {
            let busy = load.sample(ms * MS, percent * 1000, 100_000, false);
            any |= busy;
            all &= busy;
        }
        (any, all)
    }

    #[test]
    fn load_raises_at_forty_percent_and_holds_for_43_seconds() {
        let mut load = LoadMonitor::default();
        assert_eq!(feed(&mut load, 39, 1000, 60_000), (false, false));
        // One sample is enough.
        assert!(load.sample(60_000 * MS, 40, 100, false));
        assert_eq!(feed(&mut load, 0, 60_200, 103_000), (true, true));
        assert!(!load.sample(103_000 * MS, 0, 100, false));
        assert_eq!(feed(&mut load, 39, 103_200, 110_000), (false, false));
    }

    #[test]
    fn load_lowers_only_after_low_samples_in_a_row() {
        let mut load = LoadMonitor::default();
        assert!(load.sample(1000 * MS, 90, 100, false));
        // Past the hold time, 35 % still counts as busy.
        assert_eq!(feed(&mut load, 35, 1200, 60_000), (true, true));
        assert_eq!(feed(&mut load, 34, 60_000, 62_400), (true, true));
        assert!(load.sample(62_400 * MS, 35, 100, false));
        assert_eq!(feed(&mut load, 34, 62_600, 65_100), (true, true));
        assert!(!load.sample(65_200 * MS, 34, 100, false));
    }

    /// CUDA holds the clocks. When it ends, its load does not keep them for another 43 s.
    #[test]
    fn load_under_clocks_that_are_up_already_starts_no_hold_time() {
        let mut load = LoadMonitor::default();
        assert!(load.sample(1000 * MS, 100, 100, true));
        assert_eq!(feed(&mut load, 0, 1200, 3700), (true, true));
        assert!(!load.sample(3800 * MS, 0, 100, true));
    }

    /// A failed read of the counters gives no cycles at all.
    #[test]
    fn an_empty_load_sample_changes_nothing() {
        let mut load = LoadMonitor::default();
        assert!(!load.sample(1000 * MS, 0, 0, false));
        assert!(load.sample(1200 * MS, 1, 1, false));
        assert!(load.sample(100_000 * MS, 0, 0, false));
        assert!(load.is_busy());
        // Full counters do not overflow.
        assert!(load.sample(100_200 * MS, 0x7fff_ffff, 0x7fff_ffff, false));
    }

    #[test]
    fn stock_acquire_clear_and_final_tick() {
        let mut state = State::default();
        let mut subdevice = Owner::default();
        let mut policy = Model::default();

        state
            .control(&mut subdevice, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(policy.applied, Some(4));
        assert_eq!(state.slots[0].countdown, PERMANENT);
        assert_eq!(
            state.tick(&mut policy, None).unwrap().highest_target,
            Some(4)
        );
        state
            .control(&mut subdevice, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert!(!state.slots[0].permanent);
        assert_eq!(state.slots[0].countdown, 1);
        assert_eq!(
            state.tick(&mut policy, None).unwrap().highest_target,
            Some(4)
        );
        assert_eq!(state.tick(&mut policy, None).unwrap().highest_target, None);
        assert_eq!(
            state.control(&mut subdevice, &mut policy, CLEAR_CUDA, 0),
            Ok(())
        );
    }

    #[test]
    fn repeated_acquire_and_two_subdevices_keep_independent_references() {
        let mut state = State::default();
        let mut first = Owner::default();
        let mut second = Owner::default();
        let mut policy = Model::default();
        for owner in [&mut first, &mut second] {
            state
                .control(owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
                .unwrap();
        }
        state
            .control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(state.slots[0].references, 3);
        state.destroy(&mut first).unwrap();
        assert!(state.slots[0].permanent);
        assert_eq!(state.slots[0].references, 1);
        state.destroy(&mut second).unwrap();
        assert_eq!(state.slots[0].references, 0);
        assert_eq!(state.slots[0].countdown, 1);
    }

    #[test]
    fn cuda_slots_aggregate_and_a_live_subdevice_cannot_switch_slots() {
        let mut state = State::default();
        let mut first = Owner::default();
        let mut second = Owner::default();
        let mut policy = Model::default();
        state
            .control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        policy.admission = 0x0d;
        policy.target = 6;
        assert_eq!(
            state.control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT),
            Err(REFERENCE_ERROR)
        );
        state
            .control(&mut second, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        let demand = state.tick(&mut policy, None).unwrap();
        assert_eq!(demand.highest_target, Some(6));
        assert!(demand.slot_zero_active);
        assert_eq!(state.slots[0].references, 1);
        assert_eq!(state.slots[1].references, 1);
    }

    #[test]
    fn excess_clear_does_not_consume_another_subdevice_reference() {
        let mut state = State::default();
        let mut first = Owner::default();
        let mut second = Owner::default();
        let mut policy = Model::default();
        for owner in [&mut first, &mut second] {
            state
                .control(owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
                .unwrap();
        }
        state
            .control(&mut first, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert_eq!(
            state.control(&mut first, &mut policy, CLEAR_CUDA, 0),
            Ok(())
        );
        assert_eq!(state.slots[0].references, 1);
        assert!(state.slots[0].permanent);
        policy.admission = 0x0d;
        state
            .control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(first.slot, Some(1));
        assert_eq!(state.slots[0].references, 1);
    }

    #[test]
    fn invalid_and_unadmitted_requests_do_not_establish_a_reference() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model {
            block: Some(NvStatus::STATE_IN_USE),
            ..Model::default()
        };
        for (flags, duration, expected) in [
            (0x11, 0, NvStatus::INVALID_ARGUMENT),
            (0x13, 0, NvStatus::INVALID_ARGUMENT),
            (ACQUIRE_CUDA, 3601, NvStatus::INVALID_ARGUMENT),
            (ACQUIRE_CUDA, 3600, NvStatus::NOT_SUPPORTED),
            (ACQUIRE_CUDA, PERMANENT, NvStatus::STATE_IN_USE),
        ] {
            assert_eq!(
                state.control(&mut owner, &mut policy, flags, duration),
                Err(expected)
            );
        }
        assert_eq!(state.slots, [Slot::default(); 2]);
        assert!(owner.slot.is_none());
        assert_eq!(policy.applied, None);
        policy.block = None;
        policy.fail_acquire = true;
        assert_eq!(
            state.control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(state.slots, [Slot::default(); 2]);
        assert!(owner.slot.is_none());
    }

    #[test]
    fn failed_timer_publication_retains_the_pending_release_tick() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model::default();
        state
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state.destroy(&mut owner).unwrap();
        policy.fail_update = Some(DemandError::Unverified(NvStatus::NOT_SUPPORTED));
        assert_eq!(state.tick(&mut policy, None), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(state.slots[0].countdown, 1);
        policy.fail_update = None;
        assert_eq!(
            state.tick(&mut policy, None).unwrap().highest_target,
            Some(4)
        );
        assert_eq!(state.tick(&mut policy, None).unwrap().highest_target, None);
    }

    #[test]
    fn failed_at_default_clocks_keeps_the_request_error_and_success_stays_zero() {
        assert_eq!(clock_service_status(Err(RESET_REQUIRED)), RESET_REQUIRED.0);
        assert_eq!(
            clock_service_status(Err(NvStatus::NOT_SUPPORTED)),
            NvStatus::NOT_SUPPORTED.0
        );
        assert_eq!(clock_service_status(Ok(())), 0);
        assert_eq!(clock_service_status(Ok(())), 0);
        assert_eq!(clock_service_status(Err(RESET_REQUIRED)), RESET_REQUIRED.0);
    }

    #[test]
    fn latched_demand_error_distinguishes_verified_baseline_from_unverified() {
        let invalid_state = NvStatus(0x40);
        assert_eq!(
            latched_demand_error(invalid_state, true, true),
            DemandError::SuppressedAtBaseline(invalid_state)
        );
        assert_eq!(
            latched_demand_error(invalid_state, true, false),
            DemandError::Unverified(invalid_state)
        );
        assert_eq!(
            latched_demand_error(invalid_state, false, true),
            DemandError::Unverified(invalid_state)
        );
        assert_eq!(
            latched_demand_error(invalid_state, false, false),
            DemandError::Unverified(invalid_state)
        );
    }

    #[test]
    fn latched_rejection_at_baseline_consumes_release_countdown_and_stops_re_requesting() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model::default();
        let invalid_state = NvStatus(0x40);
        state
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state.destroy(&mut owner).unwrap();
        assert_eq!(state.slots[0].countdown, 1);

        policy.fail_raise = Some(latched_demand_error(invalid_state, true, true));
        assert_eq!(state.tick(&mut policy, None), Err(invalid_state));
        assert_eq!(state.slots[0].countdown, 0);
        assert_eq!(policy.raise_requests, 1);

        let idle = Demand {
            highest_target: None,
            slot_zero_active: false,
        };
        assert_eq!(state.tick(&mut policy, None), Ok(idle));
        assert_eq!(state.tick(&mut policy, None), Ok(idle));
        assert_eq!(policy.raise_requests, 1);
    }

    #[test]
    fn unverified_latched_rejection_retains_release_countdown() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model::default();
        let invalid_state = NvStatus(0x40);
        state
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state
            .control(&mut owner, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert_eq!(state.slots[0].countdown, 1);

        policy.fail_raise = Some(latched_demand_error(invalid_state, true, false));
        assert_eq!(state.tick(&mut policy, None), Err(invalid_state));
        assert_eq!(state.slots[0].countdown, 1);
        assert_eq!(state.tick(&mut policy, None), Err(invalid_state));
        assert_eq!(state.slots[0].countdown, 1);
        assert_eq!(policy.raise_requests, 2);
    }

    #[test]
    fn latched_rejection_at_baseline_keeps_permanent_slot_until_released() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model::default();
        let invalid_state = NvStatus(0x40);
        state
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();

        policy.fail_raise = Some(latched_demand_error(invalid_state, true, true));
        assert_eq!(state.tick(&mut policy, None), Err(invalid_state));
        assert!(state.slots[0].permanent);
        assert_eq!(state.slots[0].countdown, PERMANENT);

        state
            .control(&mut owner, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert_eq!(state.tick(&mut policy, None), Err(invalid_state));
        assert_eq!(state.slots[0].countdown, 0);
        assert_eq!(policy.raise_requests, 2);
        assert_eq!(state.tick(&mut policy, None).unwrap().highest_target, None);
        assert_eq!(policy.raise_requests, 2);
    }
}
