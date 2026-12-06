//! Pure `#![no_std]` Tegra194 `GV11B` runtime power-management (railgate /
//! resume re-init ordering) and fault-recovery state machine.
//!
//! This module touches no registers. GPU partition power is platform-owned on
//! Xavier (BPMP, see `gv11b_dvfs`), and no railgate register sequence is
//! present in-repo, so none is encoded here. The machine only decides:
//!
//! - which `gv11b_bringup::ORDERED_STAGES` entries run, in order, after power
//!   is restored (exactly the stages `gv11b_bringup::stage_action` marks
//!   `Run`; skipped stages stay skipped);
//! - how an error returned by a sibling `gv11b_*` module is recovered from.
//!
//! Recovery classes follow the contracts the sibling modules document:
//! `gv11b_acr::run_pmu_hs_acr` says `HaltTimeoutUnquiesced` and
//! `PostStartIoUnquiesced` leave PMU DMA unconfirmed, so buffers stay pinned
//! until a platform reset; every other ACR boot error has the PMU halted or
//! reset. Parse/validation errors are deterministic for the same inputs, so
//! retrying them cannot succeed.
//!
//! Evidence: `[A]` design over in-repo `gv11b_*` contracts only. No nvgpu
//! power sequence is transcribed and nothing here has run on GV11B silicon.

use super::gv11b_acr;
use super::gv11b_bringup::{stage_action, BringupError, Gv11bStage, StageAction, ORDERED_STAGES};
use super::gv11b_fb;
use nv_rs_abi::NvStatus;

/// Number of stages a power-on replays (`Run` entries of `ORDERED_STAGES`).
pub const RESUME_STAGE_COUNT: usize = count_run_stages();

const fn count_run_stages() -> usize {
    let mut i = 0;
    let mut n = 0;
    while i < ORDERED_STAGES.len() {
        if matches!(stage_action(ORDERED_STAGES[i]), StageAction::Run) {
            n += 1;
        }
        i += 1;
    }
    n
}

/// Index of the first `Run` stage at or after `from` in `ORDERED_STAGES`.
const fn next_run_index(from: usize) -> Option<usize> {
    let mut i = from;
    while i < ORDERED_STAGES.len() {
        if matches!(stage_action(ORDERED_STAGES[i]), StageAction::Run) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// An error reported by a sibling `gv11b_*` stage or by runtime servicing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Bringup(BringupError),
    /// `gv11b_fb` / MMU hub fault. `Io` and `Timeout` leave FB/MMU in-flight
    /// DMA ambiguous unless the caller has confirmed partition-wide engine and
    /// MMU/DMA quiescence.
    Fb {
        err: gv11b_fb::Error,
        quiesced: bool,
    },
    /// `gv11b_acr` boot or WPR1 read fault. Transient errors (including
    /// `WprReadTimeout`) replay only when the caller has confirmed GR and
    /// partition-wide engine/MMU quiescence (a WPR poll alone does not prove
    /// drain); deterministic ones such as `InvalidWpr` are fatal.
    Acr {
        err: gv11b_acr::Error,
        gr_quiesced: bool,
    },
    /// `gv11b_gr` returns raw `NvStatus` (PRI error, timeout, mailbox fail)
    /// without stopping FECS/GPCCS; the caller must confirm partition-wide
    /// quiescence before a power-cycle replay is allowed.
    Gr {
        status: NvStatus,
        quiesced: bool,
    },
    /// Partition power-off failed or aborted after hardware state may have
    /// changed; DMA stays pinned until a platform reset completes.
    PowerOffFailed,
}

/// How a fault is recovered from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    /// Engines are quiesced: power-cycle the partition and replay every stage.
    Replay,
    /// Engine or PMU DMA was not confirmed stopped: keep DMA buffers pinned
    /// until a platform reset; do not power-cycle or retry.
    PinUntilPlatformReset,
    /// Deterministic input/configuration error: retrying cannot succeed.
    Fatal,
}

/// Classifies a sibling-module error into a recovery class.
pub const fn classify(fault: Fault) -> Recovery {
    match fault {
        Fault::Bringup(_) => Recovery::Fatal,
        Fault::Fb { err, quiesced } => classify_fb(err, quiesced),
        Fault::Acr { err, gr_quiesced } => classify_acr(err, gr_quiesced),
        Fault::Gr { quiesced, .. } => replay_if_quiesced(quiesced),
        Fault::PowerOffFailed => Recovery::PinUntilPlatformReset,
    }
}

/// A transient fault may replay only once in-flight DMA is confirmed stopped.
const fn replay_if_quiesced(quiesced: bool) -> Recovery {
    if quiesced {
        Recovery::Replay
    } else {
        Recovery::PinUntilPlatformReset
    }
}

const fn classify_fb(err: gv11b_fb::Error, quiesced: bool) -> Recovery {
    match err {
        gv11b_fb::Error::Io(_) | gv11b_fb::Error::Timeout => replay_if_quiesced(quiesced),
        gv11b_fb::Error::AddressRange
        | gv11b_fb::Error::Alignment
        | gv11b_fb::Error::VideoAperture => Recovery::Fatal,
    }
}

/// See `gv11b_acr::run_pmu_hs_acr` for the buffer-lifetime contract.
const fn classify_acr(err: gv11b_acr::Error, gr_quiesced: bool) -> Recovery {
    use gv11b_acr::Error as E;
    match err {
        E::HaltTimeoutUnquiesced(_) | E::PostStartIoUnquiesced { .. } => {
            Recovery::PinUntilPlatformReset
        }
        E::Io(_) | E::WprReadTimeout | E::ScrubTimeout | E::HaltTimeout | E::AcrFailed(_) => {
            replay_if_quiesced(gr_quiesced)
        }
        E::Fw(_)
        | E::Truncated
        | E::InvalidBounds
        | E::InvalidWpr
        | E::DmaOutOfRange
        | E::BufferTooSmall
        | E::InvalidFalcons
        | E::ImemTooSmall
        | E::DmemTooSmall => Recovery::Fatal,
    }
}

/// Runtime PM state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmState {
    /// Partition unpowered; no GPU state survives. Initial state. The executor
    /// retains interruption-safe ownership of whether a `PowerOn` replay is
    /// still owed after a `PowerCycle`.
    Railgated,
    /// Replaying bring-up; `ORDERED_STAGES[next]` is the stage in flight.
    Booting { next: usize },
    /// Fully initialised and in use.
    Active,
    /// Idle and drained; may be railgated or reactivated.
    Idle,
    /// Waiting for platform executor to complete `PmAction::PowerOff(op_id)`.
    /// `PlatformResetDone(op_id)` supersedes a completion that never arrives.
    /// `pending` holds a pin-class or fatal fault raised meanwhile; it decides
    /// the state entered once the operation resolves.
    PoweringOff { op_id: u32, pending: Option<Fault> },
    /// Waiting for platform executor to complete `PmAction::PowerCycle(op_id)`.
    /// `PlatformResetDone(op_id)` supersedes a completion that never arrives.
    PowerCycling {
        op_id: u32,
        fault: Fault,
        pending: Option<Fault>,
    },
    /// Unquiesced engine or PMU DMA; only `PlatformResetDone(reset_id)` leaves
    /// this state.
    Pinned { fault: Fault, reset_id: u32 },
    /// Replay-class recovery exhausted its retry budget; only
    /// `PlatformResetDone(reset_id)` refills the budget and returns to `Railgated`.
    Exhausted { fault: Fault, reset_id: u32 },
    /// Deterministic fatal configuration/input error; terminal state.
    Failed(Fault),
}

/// Inputs to the state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmEvent {
    PowerOn,
    /// Current `Booting` stage succeeded. Executor must drain/retire all prior
    /// attempt work before issuing `PowerOn` so delayed results never cross
    /// boot attempts.
    StageDone(Gv11bStage),
    /// Current `Booting` stage failed with `Fault`. Executor must drain/retire
    /// prior attempt work before replay so stale failures never cross attempts.
    StageFailed(Gv11bStage, Fault),
    RuntimeFault(Fault),
    GoIdle,
    Busy,
    Railgate,
    /// Platform executor completed the matching `PowerOff(op_id)` or `PowerCycle(op_id)`.
    PowerOffDone(u32),
    /// Platform executor aborted the matching `PowerOff(op_id)` / `PowerCycle(op_id)`
    /// after hardware power/quiescence state may have been altered.
    PowerOffFailed(u32),
    /// Platform executor refused `PowerOff(op_id)` before touching hardware state
    /// (original drained `Idle` state remains intact). Valid only from `PoweringOff`.
    RailgateRefused(u32),
    /// The platform reset the GPU partition for the episode identified by the
    /// ID: the `op_id` of a pending `PowerOff`/`PowerCycle`, or the `reset_id`
    /// of `Pinned`/`Exhausted`. A stale or duplicate ID is rejected. For a
    /// pending power operation the executor must deliver this only after the
    /// reset has retired that operation, so it can no longer change power;
    /// any later completion for it is then rejected as stale. Refills the retry
    /// budget and returns to `Railgated`, unless a fatal fault was raised while
    /// the operation was pending.
    PlatformResetDone(u32),
}

/// What the caller must do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmAction {
    /// Run this bring-up stage, then report `StageDone`/`StageFailed`.
    RunStage(Gv11bStage),
    /// Bring-up complete; the GPU is usable.
    Ready,
    /// Nothing to do.
    None,
    /// Remove partition power (railgate entry); report completion with `op_id`.
    /// Before cutting hardware power, the executor must re-check `state()` for
    /// `pending: Some(_)` and refuse with `RailgateRefused(op_id)` if set.
    PowerOff(u32),
    /// Remove power, report `PowerOffDone(op_id)`/`PowerOffFailed(op_id)`, then
    /// send `PowerOn` to replay (retaining interruption-safe ownership of that
    /// follow-up). Before cutting hardware power, the executor must re-check
    /// `state()` for `pending: Some(_)` and abort with `PowerOffFailed(op_id)`
    /// so unquiesced DMA stays pinned.
    PowerCycle(u32),
    /// Keep DMA buffers pinned and request a platform reset; report it with
    /// `PlatformResetDone(reset_id)`.
    HoldPinned(u32),
    /// Retry budget exhausted: report the fault and request a platform reset;
    /// report it with `PlatformResetDone(reset_id)`.
    ResetRequired { fault: Fault, reset_id: u32 },
    /// Give up; report the fault. Terminal.
    Abort(Fault),
}

/// Rejected event: not valid in the current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidTransition {
    pub state: PmState,
    pub event: PmEvent,
}

/// `GV11B` runtime PM and recovery state machine.
///
/// Must be driven serially by a single synchronous executor that executes one
/// stage or power transition at a time and drains/retires older work before
/// replaying. Each `PowerOff`, `PowerCycle`, `HoldPinned` and `ResetRequired`
/// carries an ID from one monotonic sequence so stale or duplicate completions
/// and reset acknowledgments from earlier episodes are rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv11bPm {
    state: PmState,
    retry_budget: u8,
    retries_left: u8,
    next_id: u32,
}

impl Gv11bPm {
    /// Starts railgated, allowing `retry_budget` replays between successes.
    pub const fn new(retry_budget: u8) -> Self {
        Self {
            state: PmState::Railgated,
            retry_budget,
            retries_left: retry_budget,
            next_id: 1,
        }
    }

    pub const fn state(&self) -> PmState {
        self.state
    }

    pub const fn retries_left(&self) -> u8 {
        self.retries_left
    }

    /// Applies `event` and returns the caller's next action. An invalid
    /// event leaves the state unchanged.
    pub fn step(&mut self, event: PmEvent) -> Result<PmAction, InvalidTransition> {
        let invalid = InvalidTransition {
            state: self.state,
            event,
        };
        match (self.state, event) {
            (PmState::Railgated, PmEvent::PowerOn) => Ok(self.boot_from(0)),
            (PmState::Booting { next }, PmEvent::StageDone(stage)) => {
                if ORDERED_STAGES[next] != stage {
                    return Err(invalid);
                }
                Ok(self.boot_from(next + 1))
            }
            (PmState::Booting { next }, PmEvent::StageFailed(stage, fault)) => {
                if ORDERED_STAGES[next] != stage {
                    return Err(invalid);
                }
                Ok(self.recover(fault))
            }
            (PmState::Active | PmState::Idle, PmEvent::RuntimeFault(fault)) => {
                Ok(self.recover(fault))
            }
            (PmState::PoweringOff { op_id, pending }, PmEvent::RuntimeFault(fault))
                if !matches!(classify(fault), Recovery::Replay) =>
            {
                self.enter(
                    PmState::PoweringOff {
                        op_id,
                        pending: Some(escalate(pending, fault)),
                    },
                    PmAction::None,
                )
            }
            (
                PmState::PowerCycling {
                    op_id,
                    fault: cycle_fault,
                    pending,
                },
                PmEvent::RuntimeFault(fault),
            ) if !matches!(classify(fault), Recovery::Replay) => self.enter(
                PmState::PowerCycling {
                    op_id,
                    fault: cycle_fault,
                    pending: Some(escalate(pending, fault)),
                },
                PmAction::None,
            ),
            (PmState::Active, PmEvent::GoIdle) => self.enter(PmState::Idle, PmAction::None),
            (PmState::Idle, PmEvent::Busy) => self.enter(PmState::Active, PmAction::None),
            (PmState::Idle, PmEvent::Railgate) => {
                let op_id = self.alloc_id();
                self.enter(
                    PmState::PoweringOff {
                        op_id,
                        pending: None,
                    },
                    PmAction::PowerOff(op_id),
                )
            }
            (
                PmState::PoweringOff { op_id, pending }
                | PmState::PowerCycling { op_id, pending, .. },
                PmEvent::PowerOffDone(id),
            ) if id == op_id => Ok(self.resolve(pending, PmState::Railgated)),
            (PmState::PoweringOff { op_id, pending }, PmEvent::RailgateRefused(id))
                if id == op_id =>
            {
                Ok(self.resolve(pending, PmState::Idle))
            }
            (
                PmState::PoweringOff { op_id, pending }
                | PmState::PowerCycling { op_id, pending, .. },
                PmEvent::PowerOffFailed(id),
            ) if id == op_id => Ok(self.pin_or_fail(pending.unwrap_or(Fault::PowerOffFailed))),
            (
                PmState::PoweringOff { op_id, pending }
                | PmState::PowerCycling { op_id, pending, .. },
                PmEvent::PlatformResetDone(id),
            ) if id == op_id => {
                if let Some(fault) = pending.filter(|f| matches!(classify(*f), Recovery::Fatal)) {
                    return self.enter(PmState::Failed(fault), PmAction::Abort(fault));
                }
                Ok(self.reset_done())
            }
            (
                PmState::Pinned { reset_id, .. } | PmState::Exhausted { reset_id, .. },
                PmEvent::PlatformResetDone(id),
            ) if id == reset_id => Ok(self.reset_done()),
            _ => Err(invalid),
        }
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    fn reset_done(&mut self) -> PmAction {
        self.retries_left = self.retry_budget;
        self.state = PmState::Railgated;
        PmAction::None
    }

    /// Settles a resolved power operation: a fault raised while it was pending
    /// takes precedence over `clean_state`.
    fn resolve(&mut self, pending: Option<Fault>, clean_state: PmState) -> PmAction {
        if let Some(fault) = pending {
            return self.pin_or_fail(fault);
        }
        self.state = clean_state;
        PmAction::None
    }

    /// Enters `Failed` for a fatal fault, otherwise `Pinned`.
    fn pin_or_fail(&mut self, fault: Fault) -> PmAction {
        if matches!(classify(fault), Recovery::Fatal) {
            self.state = PmState::Failed(fault);
            return PmAction::Abort(fault);
        }
        let reset_id = self.alloc_id();
        self.state = PmState::Pinned { fault, reset_id };
        PmAction::HoldPinned(reset_id)
    }

    fn enter(&mut self, state: PmState, action: PmAction) -> Result<PmAction, InvalidTransition> {
        self.state = state;
        Ok(action)
    }

    /// Advances to the next `Run` stage at or after `from`, or to `Active`.
    fn boot_from(&mut self, from: usize) -> PmAction {
        let Some(next) = next_run_index(from) else {
            self.state = PmState::Active;
            self.retries_left = self.retry_budget;
            return PmAction::Ready;
        };
        self.state = PmState::Booting { next };
        PmAction::RunStage(ORDERED_STAGES[next])
    }

    fn recover(&mut self, fault: Fault) -> PmAction {
        match classify(fault) {
            Recovery::PinUntilPlatformReset | Recovery::Fatal => self.pin_or_fail(fault),
            Recovery::Replay if self.retries_left > 0 => {
                self.retries_left -= 1;
                let op_id = self.alloc_id();
                self.state = PmState::PowerCycling {
                    op_id,
                    fault,
                    pending: None,
                };
                PmAction::PowerCycle(op_id)
            }
            Recovery::Replay => {
                let reset_id = self.alloc_id();
                self.state = PmState::Exhausted { fault, reset_id };
                PmAction::ResetRequired { fault, reset_id }
            }
        }
    }
}

/// Keeps the first fault raised during a pending power operation unless a
/// later one is fatal, which must not be lost.
fn escalate(pending: Option<Fault>, fault: Fault) -> Fault {
    match pending {
        Some(prev) if matches!(classify(prev), Recovery::Fatal) => prev,
        Some(prev) if !matches!(classify(fault), Recovery::Fatal) => prev,
        _ => fault,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::gv11b_acr::QuiesceFailure;

    const TIMEOUT: Fault = Fault::Fb {
        err: gv11b_fb::Error::Timeout,
        quiesced: true,
    };

    const TIMEOUT_UNQUIESCED: Fault = Fault::Fb {
        err: gv11b_fb::Error::Timeout,
        quiesced: false,
    };

    /// Drives a full boot, returning the stages requested in order.
    fn boot(pm: &mut Gv11bPm) -> [Option<Gv11bStage>; ORDERED_STAGES.len()] {
        let mut seen = [None; ORDERED_STAGES.len()];
        let mut action = pm.step(PmEvent::PowerOn).unwrap();
        let mut n = 0;
        while let PmAction::RunStage(stage) = action {
            seen[n] = Some(stage);
            n += 1;
            action = pm.step(PmEvent::StageDone(stage)).unwrap();
        }
        assert_eq!(action, PmAction::Ready);
        assert_eq!(pm.state(), PmState::Active);
        seen
    }

    fn pinned(action: Result<PmAction, InvalidTransition>) -> u32 {
        let Ok(PmAction::HoldPinned(id)) = action else {
            panic!("expected HoldPinned, got {action:?}");
        };
        id
    }

    #[test]
    fn resume_replays_exactly_the_run_stages() {
        let mut pm = Gv11bPm::new(1);
        let seen = boot(&mut pm);
        let mut expected = [None; ORDERED_STAGES.len()];
        let mut n = 0;
        for stage in ORDERED_STAGES {
            if stage_action(stage) == StageAction::Run {
                expected[n] = Some(stage);
                n += 1;
            }
        }
        assert_eq!(n, RESUME_STAGE_COUNT);
        assert_eq!(RESUME_STAGE_COUNT, 6);
        assert_eq!(seen, expected);
        assert!(!seen.contains(&Some(Gv11bStage::Sec2Bootstrap)));
    }

    #[test]
    fn idle_railgate_resume_cycle() {
        let mut pm = Gv11bPm::new(0);
        boot(&mut pm);
        assert_eq!(pm.step(PmEvent::GoIdle), Ok(PmAction::None));
        assert_eq!(pm.step(PmEvent::Busy), Ok(PmAction::None));
        assert_eq!(pm.step(PmEvent::GoIdle), Ok(PmAction::None));
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(
            pm.state(),
            PmState::PoweringOff {
                op_id: op,
                pending: None,
            }
        );
        // PowerOn must wait until PowerOffDone completes the railgate.
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(pm.step(PmEvent::PowerOffDone(op)), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Railgated);
        boot(&mut pm);
    }

    #[test]
    fn railgate_refused_returns_to_idle_while_power_off_failed_pins() {
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op1) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::RailgateRefused(op1)), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Idle);
        assert!(pm.step(PmEvent::PowerOn).is_err());

        // Stale op1 completion is rejected once back in Idle or a later op.
        assert!(pm.step(PmEvent::PowerOffDone(op1)).is_err());

        let PmAction::PowerOff(op2) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_ne!(op1, op2);
        assert!(pm.step(PmEvent::PowerOffDone(op1)).is_err());
        let reset = pinned(pm.step(PmEvent::PowerOffFailed(op2)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: Fault::PowerOffFailed,
                reset_id: reset,
            }
        );
        assert!(pm.step(PmEvent::PlatformResetDone(op2)).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Railgated);
    }

    #[test]
    fn power_cycle_failure_pins_until_platform_reset() {
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(
            pm.state(),
            PmState::PowerCycling {
                op_id: op,
                fault: TIMEOUT,
                pending: None,
            }
        );
        assert!(pm.step(PmEvent::RailgateRefused(op)).is_err());
        let reset = pinned(pm.step(PmEvent::PowerOffFailed(op)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: Fault::PowerOffFailed,
                reset_id: reset,
            }
        );
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Railgated);
        assert_eq!(pm.retries_left(), 1);
    }

    #[test]
    fn unquiesced_fault_during_pending_power_off_forces_pin_on_completion() {
        let mut pm = Gv11bPm::new(2);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)),
            Ok(PmAction::None)
        );
        // Completing power-off or refusing railgate must still hold pinned until reset.
        let reset = pinned(pm.step(PmEvent::PowerOffDone(op)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: TIMEOUT_UNQUIESCED,
                reset_id: reset,
            }
        );
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Railgated);
    }

    #[test]
    fn unquiesced_fault_during_power_cycle_blocks_replay() {
        let mut pm = Gv11bPm::new(2);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)),
            Ok(PmAction::None)
        );
        let reset = pinned(pm.step(PmEvent::PowerOffDone(op)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: TIMEOUT_UNQUIESCED,
                reset_id: reset,
            }
        );
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.retries_left(), 2);
    }

    #[test]
    fn invalid_events_leave_state_unchanged() {
        let mut pm = Gv11bPm::new(0);
        assert!(pm.step(PmEvent::Railgate).is_err());
        assert_eq!(
            pm.step(PmEvent::PowerOn),
            Ok(PmAction::RunStage(Gv11bStage::Identify))
        );
        let before = pm.state();
        let err = pm
            .step(PmEvent::StageDone(Gv11bStage::PlatformIrq))
            .unwrap_err();
        assert_eq!(err.state, before);
        assert_eq!(pm.state(), before);
        assert!(pm.step(PmEvent::Railgate).is_err());
    }

    #[test]
    fn active_cannot_railgate_without_idle() {
        let mut pm = Gv11bPm::new(0);
        boot(&mut pm);
        assert!(pm.step(PmEvent::Railgate).is_err());
        assert_eq!(pm.state(), PmState::Active);
    }

    #[test]
    fn transient_fault_exhausted_can_recover_after_platform_reset() {
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(
            (pm.state(), pm.retries_left()),
            (
                PmState::PowerCycling {
                    op_id: op,
                    fault: TIMEOUT,
                    pending: None,
                },
                0
            )
        );
        assert_eq!(pm.step(PmEvent::PowerOffDone(op)), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Railgated);
        pm.step(PmEvent::PowerOn).unwrap();
        let Ok(PmAction::ResetRequired { fault, reset_id }) =
            pm.step(PmEvent::StageFailed(Gv11bStage::Identify, TIMEOUT))
        else {
            panic!("expected ResetRequired");
        };
        assert_eq!(fault, TIMEOUT);
        assert_eq!(pm.state(), PmState::Exhausted { fault, reset_id });
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Railgated);
        assert_eq!(pm.retries_left(), 1);
        boot(&mut pm);
    }

    #[test]
    fn successful_boot_refills_retry_budget() {
        let mut pm = Gv11bPm::new(2);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(pm.retries_left(), 1);
        assert_eq!(pm.step(PmEvent::PowerOffDone(op)), Ok(PmAction::None));
        boot(&mut pm);
        assert_eq!(pm.retries_left(), 2);
    }

    #[test]
    fn unquiesced_acr_pins_until_platform_reset() {
        let fault = Fault::Acr {
            err: gv11b_acr::Error::HaltTimeoutUnquiesced(QuiesceFailure::ResetNotAsserted(0)),
            gr_quiesced: true,
        };
        let mut pm = Gv11bPm::new(3);
        let mut action = pm.step(PmEvent::PowerOn).unwrap();
        while action != PmAction::RunStage(Gv11bStage::PmuAcrSysmemWpr) {
            let PmAction::RunStage(stage) = action else {
                panic!("boot ended early");
            };
            action = pm.step(PmEvent::StageDone(stage)).unwrap();
        }
        let reset_id = pinned(pm.step(PmEvent::StageFailed(Gv11bStage::PmuAcrSysmemWpr, fault)));
        assert_eq!(pm.state(), PmState::Pinned { fault, reset_id });
        assert_eq!(pm.retries_left(), 3);
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Railgated);
        boot(&mut pm);
    }

    #[test]
    fn fatal_faults_abort_without_retry_and_ignore_platform_reset() {
        let fault = Fault::Bringup(BringupError::UnalignedWpr);
        let mut pm = Gv11bPm::new(5);
        pm.step(PmEvent::PowerOn).unwrap();
        assert_eq!(
            pm.step(PmEvent::StageFailed(Gv11bStage::Identify, fault)),
            Ok(PmAction::Abort(fault))
        );
        assert_eq!(pm.state(), PmState::Failed(fault));
        assert_eq!(pm.retries_left(), 5);
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert!(pm.step(PmEvent::PlatformResetDone(0)).is_err());
        assert!(pm.step(PmEvent::PlatformResetDone(1)).is_err());
        assert_eq!(pm.state(), PmState::Failed(fault));
    }

    #[test]
    fn classification_follows_sibling_contracts() {
        use gv11b_acr::Error as A;
        let io = crate::gpu::gr_golden::TIMEOUT;
        let quiesce = QuiesceFailure::Io(io);
        assert_eq!(
            classify(Fault::Acr {
                err: A::PostStartIoUnquiesced {
                    cause: io,
                    reset: quiesce,
                },
                gr_quiesced: true,
            }),
            Recovery::PinUntilPlatformReset
        );
        let acr_status = gv11b_acr::AcrStatus {
            mailbox0: 1,
            mailbox1: 0,
            bar0_error: 0,
            ecc_status: 0,
        };
        for err in [
            A::Io(io),
            A::WprReadTimeout,
            A::ScrubTimeout,
            A::HaltTimeout,
            A::AcrFailed(acr_status),
        ] {
            assert_eq!(
                classify(Fault::Acr {
                    err,
                    gr_quiesced: true,
                }),
                Recovery::Replay
            );
            assert_eq!(
                classify(Fault::Acr {
                    err,
                    gr_quiesced: false,
                }),
                Recovery::PinUntilPlatformReset
            );
        }
        for err in [
            A::Truncated,
            A::InvalidWpr,
            A::DmaOutOfRange,
            A::ImemTooSmall,
        ] {
            assert_eq!(
                classify(Fault::Acr {
                    err,
                    gr_quiesced: true,
                }),
                Recovery::Fatal
            );
        }
        for err in [gv11b_fb::Error::Io(io), gv11b_fb::Error::Timeout] {
            assert_eq!(
                classify(Fault::Fb {
                    err,
                    quiesced: true,
                }),
                Recovery::Replay
            );
            assert_eq!(
                classify(Fault::Fb {
                    err,
                    quiesced: false,
                }),
                Recovery::PinUntilPlatformReset
            );
        }
        for err in [
            gv11b_fb::Error::AddressRange,
            gv11b_fb::Error::Alignment,
            gv11b_fb::Error::VideoAperture,
        ] {
            assert_eq!(
                classify(Fault::Fb {
                    err,
                    quiesced: true,
                }),
                Recovery::Fatal
            );
        }
        assert_eq!(
            classify(Fault::Gr {
                status: io,
                quiesced: true,
            }),
            Recovery::Replay
        );
        assert_eq!(
            classify(Fault::Gr {
                status: io,
                quiesced: false,
            }),
            Recovery::PinUntilPlatformReset
        );
        assert_eq!(
            classify(Fault::PowerOffFailed),
            Recovery::PinUntilPlatformReset
        );
        assert_eq!(
            classify(Fault::Bringup(BringupError::DmaOutOfRange)),
            Recovery::Fatal
        );
    }

    #[test]
    fn runtime_wpr_or_acr_without_gr_quiescence_pins_instead_of_replaying() {
        let mut pm = Gv11bPm::new(2);
        boot(&mut pm);
        let unquiesced_wpr = Fault::Acr {
            err: gv11b_acr::Error::WprReadTimeout,
            gr_quiesced: false,
        };
        let reset_id = pinned(pm.step(PmEvent::RuntimeFault(unquiesced_wpr)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: unquiesced_wpr,
                reset_id,
            }
        );
        assert_eq!(pm.retries_left(), 2);
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );

        boot(&mut pm);
        let unquiesced_acr = Fault::Acr {
            err: gv11b_acr::Error::ScrubTimeout,
            gr_quiesced: false,
        };
        let reset_id = pinned(pm.step(PmEvent::RuntimeFault(unquiesced_acr)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: unquiesced_acr,
                reset_id,
            }
        );
    }

    #[test]
    fn platform_reset_supersedes_lost_power_off_completion() {
        // Railgate whose completion is lost: the reset returns to Railgated.
        let mut pm = Gv11bPm::new(2);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(off) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::PlatformResetDone(off)), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Railgated);
        assert!(pm.step(PmEvent::PowerOffDone(off)).is_err());
        assert!(pm.step(PmEvent::PlatformResetDone(off)).is_err());
        boot(&mut pm);

        // Replay power cycle whose completion is lost: the budget is refilled.
        let PmAction::PowerCycle(cycle) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(pm.retries_left(), 1);
        assert!(pm.step(PmEvent::PlatformResetDone(off)).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(cycle)),
            Ok(PmAction::None)
        );
        assert_eq!((pm.state(), pm.retries_left()), (PmState::Railgated, 2));
        assert!(pm.step(PmEvent::PowerOffDone(cycle)).is_err());
        assert!(pm.step(PmEvent::PowerOffFailed(cycle)).is_err());
        boot(&mut pm);
    }

    #[test]
    fn platform_reset_clears_pin_queued_during_pending_power_off() {
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.step(PmEvent::PlatformResetDone(op)), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Railgated);
        boot(&mut pm);
    }

    #[test]
    fn stale_reset_ack_cannot_clear_a_later_pin() {
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let first = pinned(pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)));
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(first)),
            Ok(PmAction::None)
        );
        boot(&mut pm);
        let second = pinned(pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)));
        assert_ne!(first, second);
        // A duplicate acknowledgment of the earlier reset must not unpin.
        assert!(pm.step(PmEvent::PlatformResetDone(first)).is_err());
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(second)),
            Ok(PmAction::None)
        );
    }

    #[test]
    fn fatal_fault_during_pending_power_operation_is_retained() {
        let fatal = Fault::Bringup(BringupError::UnalignedWpr);
        // Completion of a railgate after a fatal fault must not allow bring-up.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
        // A later pin-class fault does not displace the fatal one.
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)),
            Ok(PmAction::None)
        );
        assert_eq!(
            pm.step(PmEvent::PowerOffDone(op)),
            Ok(PmAction::Abort(fatal))
        );
        assert_eq!(pm.state(), PmState::Failed(fatal));
        assert!(pm.step(PmEvent::PowerOn).is_err());

        // Same through a power cycle superseded by a platform reset.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(op)),
            Ok(PmAction::Abort(fatal))
        );
        assert_eq!(pm.state(), PmState::Failed(fatal));

        // Same through RailgateRefused and PowerOffFailed.
        for outcome in [PmEvent::RailgateRefused, PmEvent::PowerOffFailed] {
            let mut pm = Gv11bPm::new(1);
            boot(&mut pm);
            pm.step(PmEvent::GoIdle).unwrap();
            let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
                panic!("expected PowerOff");
            };
            assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
            assert_eq!(pm.step(outcome(op)), Ok(PmAction::Abort(fatal)));
            assert_eq!(pm.state(), PmState::Failed(fatal));
        }
    }

    #[test]
    fn wpr_read_timeout_replays_only_when_gr_quiesced() {
        let quiesced = Fault::Acr {
            err: gv11b_acr::Error::WprReadTimeout,
            gr_quiesced: true,
        };
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(quiesced)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(pm.step(PmEvent::PowerOffDone(op)), Ok(PmAction::None));
        boot(&mut pm);

        let invalid = Fault::Acr {
            err: gv11b_acr::Error::InvalidWpr,
            gr_quiesced: true,
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(invalid)),
            Ok(PmAction::Abort(invalid))
        );
        assert_eq!(pm.state(), PmState::Failed(invalid));
    }
}
