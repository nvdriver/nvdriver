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
//! until a platform reset; post-`STARTCPU` `Io`/`HaltTimeout` and `AcrFailed`
//! confirm PMU reset or halt, whereas `reset_pmu` errors (`Io` on `PMU_ENGINE`
//! write/readback and `ScrubTimeout` after reset release) and other
//! pre-`STARTCPU` errors return before `STARTCPU` without confirming reset or
//! halt. Partition-wide quiescence (`gr_quiesced`) is a separate requirement
//! before replay. Parse/validation errors are deterministic for the same inputs,
//! so retrying them cannot succeed.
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
    /// `gv11b_bringup` plan/validation fault. Deterministic for the same inputs,
    /// so retrying cannot succeed; if raised while runtime DMA may still be
    /// live (`quiesced: false`), DMA buffers must stay pinned until a platform
    /// reset completes before entering `Failed`.
    Bringup { err: BringupError, quiesced: bool },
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
    Gr { status: NvStatus, quiesced: bool },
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

/// Returns `true` when `fault` represents an unquiesced or potentially live-DMA
/// failure (`quiesced: false`, `gr_quiesced: false`, or `PowerOffFailed`).
const fn is_unquiesced(fault: Fault) -> bool {
    matches!(
        fault,
        Fault::Bringup {
            quiesced: false,
            ..
        } | Fault::Fb {
            quiesced: false,
            ..
        } | Fault::Acr {
            gr_quiesced: false,
            ..
        } | Fault::Gr {
            quiesced: false,
            ..
        } | Fault::PowerOffFailed
    )
}

/// Classifies a sibling-module error into a recovery class.
pub const fn classify(fault: Fault) -> Recovery {
    match fault {
        Fault::Bringup { .. } => Recovery::Fatal,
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
    /// Idle and drained with new work submission blocked; may be railgated or
    /// reactivated via `Busy`.
    Idle,
    /// Waiting for platform executor to complete `PmAction::PowerOff(op_id)`.
    /// `PlatformResetDone(op_id)` supersedes a completion that never arrives.
    /// `pending_pin`, `pending_fatal`, and `pending_replay` track faults raised
    /// meanwhile independently; they decide the state entered once the
    /// operation resolves (`pending_pin` and `pending_fatal` take precedence
    /// over `pending_replay`, while power removal on `PowerOffDone` or
    /// `PlatformResetDone` satisfies `pending_replay` via `Railgated` and
    /// subsequent boot).
    PoweringOff {
        op_id: u64,
        pending_pin: Option<Fault>,
        pending_fatal: Option<Fault>,
        pending_replay: Option<Fault>,
    },
    /// Waiting for platform executor to complete `PmAction::PowerCycle(op_id)`.
    /// `PlatformResetDone(op_id)` supersedes a completion that never arrives.
    /// `pending_pin` and `pending_fatal` track pin-class and fatal faults
    /// raised meanwhile independently.
    PowerCycling {
        op_id: u64,
        fault: Fault,
        pending_pin: Option<Fault>,
        pending_fatal: Option<Fault>,
    },
    /// Unquiesced engine or PMU DMA; only `PlatformResetDone(reset_id)` leaves
    /// this state, returning to `Railgated` when `fatal_after_reset` is
    /// `None` or entering terminal `Failed(fatal)` when `Some(fatal)`.
    Pinned {
        fault: Fault,
        reset_id: u64,
        fatal_after_reset: Option<Fault>,
    },
    /// Replay-class recovery exhausted its retry budget.
    ///
    /// - `PlatformResetDone(reset_id)` returns to `Railgated` and refills the
    ///   budget when `fatal_after_reset` is `None`, or enters terminal
    ///   `Failed(fatal)` when `Some(fatal)`.
    /// - A quiesced fatal `RuntimeFault` records `fatal_after_reset` if unset
    ///   and remains in `Exhausted` under the same `reset_id`.
    /// - A pin-class or unquiesced fatal `RuntimeFault` escalates to
    ///   `Pinned` under the same `reset_id`
    ///   (`EscalateReset { reset_id, fatal }`), preserving any recorded
    ///   `fatal_after_reset`.
    Exhausted {
        fault: Fault,
        reset_id: u64,
        fatal_after_reset: Option<Fault>,
    },
    /// Deterministic fatal configuration/input error; terminal state.
    Failed(Fault),
    /// Episode ID counter (`u64::MAX`) was exhausted before a nonzero reset ID
    /// could be minted; terminal state. `pin_dma` records whether DMA buffers
    /// must stay pinned until a platform reset or partition power removal
    /// completes during teardown.
    IdExhausted { fault: Fault, pin_dma: bool },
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
    /// Reports a runtime fault. When the fault is raised from `Active` (where
    /// the work-submission barrier is open), the executor may report a quiesced
    /// fault (`quiesced: true` / `gr_quiesced: true`) ONLY after closing the
    /// work-submission barrier (preventing new work submission) and confirming
    /// partition-wide engine and MMU/DMA quiescence under that closed barrier,
    /// keeping the barrier closed until `PmAction::Ready` or terminal teardown;
    /// if quiescence cannot be confirmed under the closed barrier, the executor
    /// must classify the fault as unquiesced (`quiesced: false` /
    /// `gr_quiesced: false`) so the pinned outcome applies.
    RuntimeFault(Fault),
    /// Transition from `Active` to `Idle`. Before sending `GoIdle`, the
    /// executor must have the work-submission barrier (preventing new work
    /// submission) already closed when partition-wide engine and MMU/DMA
    /// quiescence is confirmed—or re-confirm quiescence after closing the
    /// barrier—so quiescence holds when `GoIdle` is sent and when power is
    /// removed. The barrier must remain closed across `Idle`, `PoweringOff`,
    /// `PowerCycling`, and any `RailgateRefused(op_id)` return to `Idle`, and is
    /// lifted only after `Busy` returns the machine to `Active` (or after a
    /// fresh boot completes with `PmAction::Ready`). The pending-fault re-check
    /// before cutting power in `PowerOff` is a separate safeguard, not a
    /// substitute for this pre-idle barrier and drain.
    GoIdle,
    Busy,
    Railgate,
    /// Platform executor completed the matching `PowerOff(op_id)` or `PowerCycle(op_id)`.
    ///
    /// Delivery order with `RuntimeFault`: any `RuntimeFault` raised while the
    /// retiring `PowerOff(op_id)` or `PowerCycle(op_id)` operation is active MUST
    /// be delivered BEFORE `PowerOffDone(op_id)` so a fatal fault settles in
    /// `Failed(fatal)` rather than being rejected in `Railgated` and allowing a
    /// subsequent `PowerOn`. A clean completion with no queued fault still
    /// enters `Railgated` and permits boot.
    PowerOffDone(u64),
    /// Platform executor aborted the matching `PowerOff(op_id)` / `PowerCycle(op_id)`
    /// after hardware power/quiescence state may have been altered.
    ///
    /// Delivery order with `PlatformResetDone`: if a platform reset already
    /// retired the pending power operation, deliver `PlatformResetDone(op_id)`
    /// instead of `PowerOffFailed(op_id)` (a late `PowerOffFailed(op_id)` is
    /// rejected as stale). Conversely, if `PowerOffFailed(op_id)` arrives
    /// first, `Pinned` mints a fresh `reset_id` (`HoldPinned(reset_id)` or
    /// `AbortPinned { fault, reset_id }`); `PlatformResetDone(op_id)` is then
    /// rejected as stale, and any platform reset after the failure must be
    /// acknowledged with `PlatformResetDone(reset_id)`.
    PowerOffFailed(u64),
    /// Platform executor refused `PowerOff(op_id)` before touching hardware state
    /// (original drained `Idle` state remains intact). Valid only from
    /// `PoweringOff`.
    ///
    /// Delivery order with `RuntimeFault`: any `RuntimeFault` raised while the
    /// retiring `PowerOff(op_id)` operation is active MUST be delivered BEFORE
    /// `RailgateRefused(op_id)` so pending replay, pin, or fatal obligations
    /// take precedence over a clean return to `Idle` (while a clean refusal
    /// with no queued fault still returns `Idle`).
    ///
    /// - If `pending_pin` or `pending_fatal` is set, those obligations take
    ///   precedence (`Pinned` with `HoldPinned`/`AbortPinned`, or `Failed` with
    ///   `Abort`).
    /// - Otherwise, if `pending_replay` is set, starts recovery instead of
    ///   returning to `Idle`: `PowerCycling` (`PmAction::PowerCycle`) when
    ///   retries remain, or `Exhausted` (`PmAction::ResetRequired`) when none
    ///   remain.
    /// - Otherwise (a clean refusal), returns to `Idle` (`PmAction::None`).
    ///
    /// In both the clean-refusal and pending-replay outcomes, the `GoIdle`
    /// work-submission barrier remains active until `Busy` returns the machine
    /// to `Active` or a fresh boot completes with `PmAction::Ready`.
    RailgateRefused(u64),
    /// Platform executor aborted the matching `PowerCycle(op_id)` before
    /// cutting hardware power (having confirmed quiescence without altering
    /// hardware power state) after observing `pending_pin` or `pending_fatal`.
    /// Valid only from `PowerCycling` when `pending_pin` or `pending_fatal` is
    /// set:
    ///
    /// - If only a quiesced `pending_fatal` is set (`pending_pin: None`),
    ///   transitions directly to terminal `Failed(fatal)` with
    ///   `PmAction::Abort(fatal)` (no DMA pin, no platform reset).
    /// - If `pending_pin` is set (a pin-class fault or unquiesced fatal fault),
    ///   transitions to `Pinned` (`HoldPinned(reset_id)` or
    ///   `AbortPinned { fault: fatal, reset_id }`) until
    ///   `PlatformResetDone(reset_id)`.
    PowerCycleAborted(u64),
    /// The platform reset the GPU partition for the episode identified by the
    /// ID: the `op_id` of a pending `PowerOff`/`PowerCycle`, or the `reset_id`
    /// of `Pinned`/`Exhausted`. A stale, duplicate, or zero (`0`) ID is
    /// rejected.
    ///
    /// Delivery order with `PowerOffFailed` and `RuntimeFault`: for a pending
    /// power operation (`PowerOff`/`PowerCycle`), pin, or exhaustion reset, any
    /// `RuntimeFault` raised while that operation or reset is active MUST be
    /// delivered BEFORE `PlatformResetDone(op_id)` (or `PlatformResetDone(reset_id)`),
    /// before the reset acknowledgment retires the episode into `Railgated`. Once
    /// `PlatformResetDone` enters `Railgated`, any late `RuntimeFault` from that
    /// retiring operation is rejected as an invalid transition
    /// (`InvalidTransition`), so the executor must flush/deliver pending faults
    /// from the retiring operation first. Likewise, for a pending power
    /// operation the executor must deliver `PlatformResetDone(op_id)` only after
    /// the reset has retired that operation, instead of `PowerOffFailed(op_id)`;
    /// any later completion (`PowerOffDone`/`PowerOffFailed`) for it is then
    /// rejected as stale. If `PowerOffFailed(op_id)` was delivered first,
    /// `Pinned` mints a fresh `reset_id`, `PlatformResetDone(op_id)` is
    /// rejected as stale, and any reset performed after that failure must be
    /// acknowledged with `PlatformResetDone(reset_id)`.
    ///
    /// Refills the retry budget and returns to `Railgated`, unless a fatal
    /// fault was raised while the operation, pin, or exhaustion reset was
    /// active, in which case the machine enters terminal `Failed(fatal)`.
    PlatformResetDone(u64),
}

/// What the caller must do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmAction {
    /// Run this bring-up stage, then report `StageDone`/`StageFailed`.
    RunStage(Gv11bStage),
    /// Bring-up complete; the GPU is usable.
    Ready,
    /// Nothing new to dispatch.
    ///
    /// Note on in-flight DMA pins: when `step()` returns `PmAction::None` while
    /// a `PowerOff` or `PowerCycle` is already in flight and `state()` carries
    /// `pending_pin: Some(_)` (from a pin-class or unquiesced fault), the
    /// executor MUST honor `pending_pin` and keep DMA buffers pinned
    /// immediately (before releasing DMA buffers on any error or teardown path)
    /// while waiting for the in-flight power operation to settle, rather than
    /// starting a second platform reset prematurely.
    None,
    /// Remove partition power (railgate entry); report completion with `op_id`.
    /// Before cutting hardware power, the executor must re-check `state()` for
    /// `pending_pin: Some(_)` or `pending_fatal: Some(_)`:
    /// - If either is set and the partition remains in its original drained
    ///   state (no hardware state mutated), refuse cleanly with
    ///   `RailgateRefused(op_id)` (which resolves a quiesced-only `pending_fatal`
    ///   to `Failed(fatal)` / `PmAction::Abort(fatal)` without a pin).
    /// - If railgate preparation may already have altered hardware state or
    ///   compromised quiescence (including when only a quiesced fatal fault is
    ///   pending), deliver `PowerOffFailed(op_id)` instead so DMA stays pinned
    ///   under `Fault::PowerOffFailed` until `PlatformResetDone(reset_id)`.
    PowerOff(u64),
    /// Power-cycle the partition for replay recovery:
    ///
    /// 1. Before cutting hardware power (whether entered from `Active` via a
    ///    quiesced fault, from `Booting`, or via `RailgateRefused` with
    ///    `pending_replay`), establish a work-submission barrier (preventing
    ///    new submissions) and confirm partition-wide engine and MMU/DMA
    ///    quiescence without altering hardware power state, keeping that
    ///    barrier active until a fresh boot completes with `PmAction::Ready`
    ///    (or terminal teardown); then re-check `state()` for
    ///    `pending_pin: Some(_)` or `pending_fatal: Some(_)`:
    ///    - If set, abort without cutting power by delivering
    ///      `PowerCycleAborted(op_id)` — which resolves a quiesced-only
    ///      `pending_fatal` straight to `Failed(fatal)`
    ///      (`PmAction::Abort(fatal)`) with no pin or reset, while preserving
    ///      `Pinned` (`HoldPinned`/`AbortPinned`) whenever `pending_pin` is
    ///      set.
    ///    - If the drain check itself failed or hardware power/quiescence state
    ///      may have been altered, deliver `PowerOffFailed(op_id)` instead so
    ///      DMA stays pinned under `Fault::PowerOffFailed` until
    ///      `PlatformResetDone(reset_id)`.
    /// 2. On clean power-off, report `PowerOffDone(op_id)`. Both
    ///    `PowerOffDone(op_id)` (when it resolves to `Railgated` with
    ///    `PmAction::None`) and a reset-superseded `PlatformResetDone(op_id)`
    ///    while in `PowerCycling`—which also resolves to `Railgated` with
    ///    `PmAction::None` (refilling the retry budget) unless `pending_fatal`
    ///    is set (entering `Failed(fatal)` with `PmAction::Abort(fatal)`)—lead
    ///    to `PowerOn`: the executor must restore platform power before sending
    ///    `PowerOn`, retaining interruption-safe ownership of that follow-up if
    ///    deferred.
    /// 3. On failed power-off, report `PowerOffFailed(op_id)`. The machine
    ///    enters `Pinned` (`HoldPinned(reset_id)` or `AbortPinned`); the
    ///    executor must NOT send `PowerOn`, and must keep DMA pinned until it
    ///    reports `PlatformResetDone(reset_id)`.
    PowerCycle(u64),
    /// Freshly minted reset episode: keep DMA buffers pinned and request a
    /// platform reset; report it with `PlatformResetDone(reset_id)`. The
    /// executor must establish/maintain a work-submission barrier (preventing
    /// new submissions) before requesting the platform reset and keep it active
    /// until `PmAction::Ready` or terminal teardown, without requiring a
    /// successful DMA drain on paths where DMA quiescence could not be
    /// confirmed. A subsequent fatal fault before reset escalates under the
    /// same `reset_id` via `EscalateReset`. If the platform rejects a reset
    /// request, the executor retains ownership of that reset episode and MUST
    /// either retry the reset under the same `reset_id` or tear down the
    /// partition while keeping the work-submission barrier closed and DMA
    /// buffers pinned until `PlatformResetDone(reset_id)` or partition power
    /// removal completes.
    HoldPinned(u64),
    /// Freshly minted reset episode for a deterministic fatal fault raised
    /// alongside unconfirmed DMA quiescence: report `fault`, keep DMA buffers
    /// pinned until a platform reset completes, then report
    /// `PlatformResetDone(reset_id)`, after which the machine enters terminal
    /// `PmState::Failed(fault)` instead of `Railgated`. The executor must
    /// establish/maintain a work-submission barrier (preventing new
    /// submissions) before requesting the platform reset and keep it active
    /// until `PmAction::Ready` or terminal teardown, without requiring a
    /// successful DMA drain on paths where DMA quiescence could not be
    /// confirmed. If the platform rejects the reset request, the executor
    /// retains ownership and MUST either retry under the same `reset_id` or
    /// tear down the partition while keeping the barrier closed and DMA pinned
    /// until `PlatformResetDone(reset_id)` or partition power removal completes.
    AbortPinned { fault: Fault, reset_id: u64 },
    /// Freshly minted reset episode after retry budget exhaustion: report the
    /// fault and request a platform reset; report it with
    /// `PlatformResetDone(reset_id)`. The executor must establish/maintain a
    /// work-submission barrier (preventing new submissions) before requesting
    /// the platform reset and keep it active until `PmAction::Ready` or
    /// terminal teardown, without requiring a successful DMA drain on paths
    /// where DMA quiescence could not be confirmed. If a quiesced fatal fault
    /// arrives before that reset completes, `PlatformResetDone(reset_id)`
    /// enters terminal `PmState::Failed(fatal)` (`PmAction::Abort(fatal)`)
    /// instead of `Railgated`. If a pin-class or unquiesced fatal fault
    /// arrives before reset, the machine escalates to `PmState::Pinned` under
    /// the same `reset_id` via `EscalateReset { reset_id, fatal }`. When entered
    /// from a quiesced fault raised in `Active`, the no-pin contract relies on
    /// the executor having closed the work-submission barrier and confirmed
    /// partition-wide engine and MMU/DMA quiescence under that closed barrier
    /// before reporting the fault as quiesced (otherwise it must be reported
    /// unquiesced so `HoldPinned` / `IdExhausted { pin_dma: true }` applies).
    /// If the platform rejects the reset request, the executor retains
    /// ownership of that reset episode and MUST either retry under the same
    /// `reset_id` or tear down the partition while keeping the barrier closed
    /// and DMA pinned until `PlatformResetDone(reset_id)` or partition power
    /// removal completes.
    ResetRequired { fault: Fault, reset_id: u64 },
    /// Escalates an already-outstanding platform reset episode (`reset_id` was
    /// previously issued by `ResetRequired` or `HoldPinned`): do NOT request a
    /// second platform reset. Keep DMA buffers pinned until
    /// `PlatformResetDone(reset_id)` completes; if `fatal` is `Some(f)`, report
    /// `f` and enter terminal `PmState::Failed(f)` when that reset finishes.
    EscalateReset { reset_id: u64, fatal: Option<Fault> },
    /// Give up; report the fault (no DMA pin obligation). Terminal.
    ///
    /// For a fatal fault raised from `Active`, this no-pin contract requires
    /// that the executor closed the work-submission barrier and confirmed
    /// partition-wide engine and MMU/DMA quiescence under that closed barrier
    /// before reporting the fault as quiesced (otherwise it must be reported
    /// unquiesced so `AbortPinned` / `IdExhausted { pin_dma: true }` applies),
    /// and that the barrier remains closed through terminal teardown.
    Abort(Fault),
    /// Episode ID counter (`u64::MAX`) was exhausted before a nonzero reset ID
    /// could be minted; no further transitions or `PlatformResetDone`
    /// acknowledgements are possible. Terminal.
    ///
    /// The executor must establish/maintain the work-submission barrier, report
    /// `fault`, and tear down the device instance:
    /// - When `pin_dma` is `true`, keep DMA buffers pinned until a platform reset
    ///   or partition power removal completes before freeing them during teardown.
    /// - When `pin_dma` is `false`, release DMA buffers normally after quiescence
    ///   during teardown.
    IdExhausted { fault: Fault, pin_dma: bool },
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
/// replaying. Episode ID uniqueness and stale-acknowledgment rejection are
/// scoped to a single `Gv11bPm` machine lifetime: this type is intentionally
/// neither `Clone` nor `Copy` so saved snapshots cannot rewind the allocator
/// and reuse an ID (callers may still copy the inspection state returned by
/// `state()`), and an executor must drain/retire all completions and reset
/// acknowledgments from a previous machine before replacing it with a new
/// `Gv11bPm`.
///
/// Each `PowerOff`, `PowerCycle`, `HoldPinned`, `AbortPinned`, and
/// `ResetRequired` (and `EscalateReset`) carries an ID from one monotonic
/// sequence so stale or duplicate completions and reset acknowledgments from
/// earlier episodes are rejected; episode IDs are monotonic non-zero `u64`
/// values that never wrap (`0` is never minted or accepted by
/// `PlatformResetDone`, and counter exhaustion transitions to terminal
/// `PmState::IdExhausted` / `PmAction::IdExhausted`).
#[derive(Debug, PartialEq, Eq)]
pub struct Gv11bPm {
    state: PmState,
    retry_budget: u8,
    retries_left: u8,
    next_id: Option<u64>,
}

impl Gv11bPm {
    /// Starts railgated, allowing `retry_budget` replays between successes.
    pub const fn new(retry_budget: u8) -> Self {
        Self {
            state: PmState::Railgated,
            retry_budget,
            retries_left: retry_budget,
            next_id: Some(1),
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
            (
                PmState::PoweringOff {
                    op_id,
                    pending_pin,
                    pending_fatal,
                    pending_replay,
                },
                PmEvent::RuntimeFault(fault),
            ) => {
                let (pending_pin, pending_fatal) =
                    record_pending(pending_pin, pending_fatal, fault);
                let pending_replay = if matches!(classify(fault), Recovery::Replay) {
                    pending_replay.or(Some(fault))
                } else {
                    pending_replay
                };
                self.enter(
                    PmState::PoweringOff {
                        op_id,
                        pending_pin,
                        pending_fatal,
                        pending_replay,
                    },
                    PmAction::None,
                )
            }
            (
                PmState::PowerCycling {
                    op_id,
                    fault: cycle_fault,
                    pending_pin,
                    pending_fatal,
                },
                PmEvent::RuntimeFault(fault),
            ) if !matches!(classify(fault), Recovery::Replay) => {
                let (pending_pin, pending_fatal) =
                    record_pending(pending_pin, pending_fatal, fault);
                self.enter(
                    PmState::PowerCycling {
                        op_id,
                        fault: cycle_fault,
                        pending_pin,
                        pending_fatal,
                    },
                    PmAction::None,
                )
            }
            (PmState::Active, PmEvent::GoIdle) => self.enter(PmState::Idle, PmAction::None),
            (PmState::Idle, PmEvent::Busy) => self.enter(PmState::Active, PmAction::None),
            (PmState::Idle, PmEvent::Railgate) => {
                let Some(op_id) = self.alloc_id() else {
                    return Err(invalid);
                };
                self.enter(
                    PmState::PoweringOff {
                        op_id,
                        pending_pin: None,
                        pending_fatal: None,
                        pending_replay: None,
                    },
                    PmAction::PowerOff(op_id),
                )
            }
            (
                PmState::PoweringOff {
                    op_id,
                    pending_pin,
                    pending_fatal,
                    ..
                }
                | PmState::PowerCycling {
                    op_id,
                    pending_pin,
                    pending_fatal,
                    ..
                },
                PmEvent::PowerOffDone(id),
            ) if id != 0 && id == op_id => {
                Ok(self.resolve(pending_pin, pending_fatal, PmState::Railgated))
            }
            (
                PmState::PoweringOff {
                    op_id,
                    pending_pin,
                    pending_fatal,
                    pending_replay,
                },
                PmEvent::RailgateRefused(id),
            ) if id != 0 && id == op_id => {
                if pending_pin.is_some() || pending_fatal.is_some() {
                    Ok(self.resolve(pending_pin, pending_fatal, PmState::Idle))
                } else if let Some(replay) = pending_replay {
                    Ok(self.recover(replay))
                } else {
                    self.enter(PmState::Idle, PmAction::None)
                }
            }
            (
                PmState::PowerCycling {
                    op_id,
                    pending_pin,
                    pending_fatal,
                    ..
                },
                PmEvent::PowerCycleAborted(id),
            ) if id != 0 && id == op_id && (pending_pin.is_some() || pending_fatal.is_some()) => {
                Ok(self.resolve(pending_pin, pending_fatal, PmState::Railgated))
            }
            (
                PmState::PoweringOff {
                    op_id,
                    pending_pin,
                    pending_fatal,
                    ..
                }
                | PmState::PowerCycling {
                    op_id,
                    pending_pin,
                    pending_fatal,
                    ..
                },
                PmEvent::PowerOffFailed(id),
            ) if id != 0 && id == op_id => {
                let pin = pending_pin.unwrap_or(Fault::PowerOffFailed);
                Ok(self.resolve(Some(pin), pending_fatal, PmState::Railgated))
            }
            (
                PmState::PoweringOff {
                    op_id,
                    pending_fatal,
                    ..
                }
                | PmState::PowerCycling {
                    op_id,
                    pending_fatal,
                    ..
                },
                PmEvent::PlatformResetDone(id),
            ) if id != 0 && id == op_id => {
                if let Some(fatal) = pending_fatal {
                    return self.enter(PmState::Failed(fatal), PmAction::Abort(fatal));
                }
                Ok(self.reset_done())
            }
            (
                PmState::Pinned {
                    fault: pin_fault,
                    reset_id,
                    fatal_after_reset,
                },
                PmEvent::RuntimeFault(fault),
            ) if matches!(classify(fault), Recovery::Fatal) => {
                let action = if fatal_after_reset.is_none() {
                    PmAction::EscalateReset {
                        reset_id,
                        fatal: Some(fault),
                    }
                } else {
                    PmAction::None
                };
                self.enter(
                    PmState::Pinned {
                        fault: pin_fault,
                        reset_id,
                        fatal_after_reset: Some(fatal_after_reset.unwrap_or(fault)),
                    },
                    action,
                )
            }
            (
                PmState::Pinned {
                    reset_id,
                    fatal_after_reset,
                    ..
                },
                PmEvent::PlatformResetDone(id),
            ) if id != 0 && id == reset_id => {
                if let Some(fatal) = fatal_after_reset {
                    return self.enter(PmState::Failed(fatal), PmAction::None);
                }
                Ok(self.reset_done())
            }
            (
                PmState::Exhausted {
                    fault: replay_fault,
                    reset_id,
                    fatal_after_reset,
                },
                PmEvent::RuntimeFault(fault),
            ) if !matches!(classify(fault), Recovery::Replay) => {
                match record_pending(None, fatal_after_reset, fault) {
                    (Some(pin_fault), Some(fatal)) => self.enter(
                        PmState::Pinned {
                            fault: pin_fault,
                            reset_id,
                            fatal_after_reset: Some(fatal),
                        },
                        PmAction::EscalateReset {
                            reset_id,
                            fatal: Some(fatal),
                        },
                    ),
                    (Some(pin_fault), None) => self.enter(
                        PmState::Pinned {
                            fault: pin_fault,
                            reset_id,
                            fatal_after_reset: None,
                        },
                        PmAction::EscalateReset {
                            reset_id,
                            fatal: None,
                        },
                    ),
                    (None, Some(fatal)) => self.enter(
                        PmState::Exhausted {
                            fault: replay_fault,
                            reset_id,
                            fatal_after_reset: Some(fatal),
                        },
                        PmAction::None,
                    ),
                    (None, None) => unreachable!("non-replay fault sets pin or fatal"),
                }
            }
            (
                PmState::Exhausted {
                    reset_id,
                    fatal_after_reset,
                    ..
                },
                PmEvent::PlatformResetDone(id),
            ) if id != 0 && id == reset_id => {
                if let Some(fatal) = fatal_after_reset {
                    return self.enter(PmState::Failed(fatal), PmAction::Abort(fatal));
                }
                Ok(self.reset_done())
            }
            _ => Err(invalid),
        }
    }

    fn alloc_id(&mut self) -> Option<u64> {
        let id = self.next_id?;
        self.next_id = id.checked_add(1);
        Some(id)
    }

    fn reset_done(&mut self) -> PmAction {
        self.retries_left = self.retry_budget;
        self.state = PmState::Railgated;
        PmAction::None
    }

    /// Settles a resolved power operation from its independent pin and fatal
    /// fault obligations, falling back to `clean_state` when neither exists.
    fn resolve(
        &mut self,
        pending_pin: Option<Fault>,
        pending_fatal: Option<Fault>,
        clean_state: PmState,
    ) -> PmAction {
        match (pending_pin, pending_fatal) {
            (Some(pin), Some(fatal)) => {
                let Some(reset_id) = self.alloc_id() else {
                    self.state = PmState::IdExhausted {
                        fault: fatal,
                        pin_dma: true,
                    };
                    return PmAction::IdExhausted {
                        fault: fatal,
                        pin_dma: true,
                    };
                };
                self.state = PmState::Pinned {
                    fault: pin,
                    reset_id,
                    fatal_after_reset: Some(fatal),
                };
                PmAction::AbortPinned {
                    fault: fatal,
                    reset_id,
                }
            }
            (Some(pin), None) => {
                let Some(reset_id) = self.alloc_id() else {
                    self.state = PmState::IdExhausted {
                        fault: pin,
                        pin_dma: true,
                    };
                    return PmAction::IdExhausted {
                        fault: pin,
                        pin_dma: true,
                    };
                };
                self.state = PmState::Pinned {
                    fault: pin,
                    reset_id,
                    fatal_after_reset: None,
                };
                PmAction::HoldPinned(reset_id)
            }
            (None, Some(fatal)) => {
                self.state = PmState::Failed(fatal);
                PmAction::Abort(fatal)
            }
            (None, None) => {
                self.state = clean_state;
                PmAction::None
            }
        }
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
            Recovery::PinUntilPlatformReset => self.resolve(Some(fault), None, PmState::Railgated),
            Recovery::Fatal => {
                let pin = if is_unquiesced(fault) {
                    Some(fault)
                } else {
                    None
                };
                self.resolve(pin, Some(fault), PmState::Railgated)
            }
            Recovery::Replay => {
                if self.retries_left > 0 {
                    if let Some(op_id) = self.alloc_id() {
                        self.retries_left -= 1;
                        self.state = PmState::PowerCycling {
                            op_id,
                            fault,
                            pending_pin: None,
                            pending_fatal: None,
                        };
                        return PmAction::PowerCycle(op_id);
                    }
                }
                let Some(reset_id) = self.alloc_id() else {
                    self.state = PmState::IdExhausted {
                        fault,
                        pin_dma: false,
                    };
                    return PmAction::IdExhausted {
                        fault,
                        pin_dma: false,
                    };
                };
                self.state = PmState::Exhausted {
                    fault,
                    reset_id,
                    fatal_after_reset: None,
                };
                PmAction::ResetRequired { fault, reset_id }
            }
        }
    }
}

/// Records pin-class and fatal faults independently during a pending power
/// operation, preserving the first fault seen in each obligation class.
fn record_pending(
    pending_pin: Option<Fault>,
    pending_fatal: Option<Fault>,
    fault: Fault,
) -> (Option<Fault>, Option<Fault>) {
    match classify(fault) {
        Recovery::PinUntilPlatformReset => (pending_pin.or(Some(fault)), pending_fatal),
        Recovery::Fatal => {
            let pin = if is_unquiesced(fault) {
                pending_pin.or(Some(fault))
            } else {
                pending_pin
            };
            (pin, pending_fatal.or(Some(fault)))
        }
        Recovery::Replay => (pending_pin, pending_fatal),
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

    fn pinned(action: Result<PmAction, InvalidTransition>) -> u64 {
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
                pending_pin: None,
                pending_fatal: None,
                pending_replay: None,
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
                fatal_after_reset: None,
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
                pending_pin: None,
                pending_fatal: None,
            }
        );
        assert!(pm.step(PmEvent::RailgateRefused(op)).is_err());
        let reset = pinned(pm.step(PmEvent::PowerOffFailed(op)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: Fault::PowerOffFailed,
                reset_id: reset,
                fatal_after_reset: None,
            }
        );
        assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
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
                fatal_after_reset: None,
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
                fatal_after_reset: None,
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
                    pending_pin: None,
                    pending_fatal: None,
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
        assert_eq!(
            pm.state(),
            PmState::Exhausted {
                fault,
                reset_id,
                fatal_after_reset: None,
            }
        );
        assert!(pm.step(PmEvent::RuntimeFault(TIMEOUT)).is_err());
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
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault,
                reset_id,
                fatal_after_reset: None,
            }
        );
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
        let fault = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };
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
        for quiesced in [true, false] {
            assert_eq!(
                classify(Fault::Bringup {
                    err: BringupError::DmaOutOfRange,
                    quiesced,
                }),
                Recovery::Fatal
            );
        }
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
                fatal_after_reset: None,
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
                fatal_after_reset: None,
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
        let fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };
        // Fatal-only during PoweringOff resolves directly to Failed(fatal) on
        // PowerOffDone, RailgateRefused, and PlatformResetDone(op).
        for outcome in [
            PmEvent::PowerOffDone,
            PmEvent::RailgateRefused,
            PmEvent::PlatformResetDone,
        ] {
            let mut pm = Gv11bPm::new(1);
            boot(&mut pm);
            pm.step(PmEvent::GoIdle).unwrap();
            let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
                panic!("expected PowerOff");
            };
            assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
            assert_eq!(pm.step(outcome(op)), Ok(PmAction::Abort(fatal)));
            assert_eq!(pm.state(), PmState::Failed(fatal));
            assert!(pm.step(PmEvent::PowerOn).is_err());
        }

        // Fatal-only during PowerCycling resolves to Failed(fatal) on
        // PowerOffDone and PlatformResetDone(op).
        for outcome in [PmEvent::PowerOffDone, PmEvent::PlatformResetDone] {
            let mut pm = Gv11bPm::new(1);
            boot(&mut pm);
            let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
                panic!("expected PowerCycle");
            };
            assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
            assert_eq!(pm.step(outcome(op)), Ok(PmAction::Abort(fatal)));
            assert_eq!(pm.state(), PmState::Failed(fatal));
            assert!(pm.step(PmEvent::PowerOn).is_err());
        }

        // Pin-then-fatal through a power cycle superseded by a platform reset:
        // PlatformResetDone(op) discharges the pin and goes straight to Failed(fatal).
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
        assert!(pm.step(PmEvent::PowerOn).is_err());
    }

    #[test]
    fn pin_and_fatal_faults_are_tracked_independently_until_reset() {
        let fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };
        let second_fatal = Fault::Fb {
            err: gv11b_fb::Error::Alignment,
            quiesced: true,
        };
        let second_pin = Fault::Gr {
            status: crate::gpu::gr_golden::TIMEOUT,
            quiesced: false,
        };

        // Both fault orderings (fatal-then-pin, pin-then-fatal) across
        // PoweringOff (PowerOffDone, RailgateRefused) and PowerCycling
        // (PowerOffDone) must return AbortPinned and hold DMA pinned until
        // PlatformResetDone(reset_id), then transition to terminal Failed(fatal).
        for (first, second) in [(fatal, TIMEOUT_UNQUIESCED), (TIMEOUT_UNQUIESCED, fatal)] {
            for outcome in [PmEvent::PowerOffDone, PmEvent::RailgateRefused] {
                let mut pm = Gv11bPm::new(1);
                boot(&mut pm);
                pm.step(PmEvent::GoIdle).unwrap();
                let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
                    panic!("expected PowerOff");
                };
                assert_eq!(pm.step(PmEvent::RuntimeFault(first)), Ok(PmAction::None));
                assert_eq!(pm.step(PmEvent::RuntimeFault(second)), Ok(PmAction::None));
                // Additional faults in either class do not displace the first.
                assert_eq!(
                    pm.step(PmEvent::RuntimeFault(second_pin)),
                    Ok(PmAction::None)
                );
                assert_eq!(
                    pm.step(PmEvent::RuntimeFault(second_fatal)),
                    Ok(PmAction::None)
                );
                let Ok(PmAction::AbortPinned { fault, reset_id }) = pm.step(outcome(op)) else {
                    panic!("expected AbortPinned");
                };
                assert_eq!(fault, fatal);
                assert_eq!(
                    pm.state(),
                    PmState::Pinned {
                        fault: TIMEOUT_UNQUIESCED,
                        reset_id,
                        fatal_after_reset: Some(fatal),
                    }
                );
                assert!(pm.step(PmEvent::PowerOn).is_err());
                assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
                assert_eq!(
                    pm.step(PmEvent::PlatformResetDone(reset_id)),
                    Ok(PmAction::None)
                );
                assert_eq!(pm.state(), PmState::Failed(fatal));
                assert!(pm.step(PmEvent::PowerOn).is_err());
            }

            let mut pm = Gv11bPm::new(1);
            boot(&mut pm);
            let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
                panic!("expected PowerCycle");
            };
            assert_eq!(pm.step(PmEvent::RuntimeFault(first)), Ok(PmAction::None));
            assert_eq!(pm.step(PmEvent::RuntimeFault(second)), Ok(PmAction::None));
            let Ok(PmAction::AbortPinned { fault, reset_id }) = pm.step(PmEvent::PowerOffDone(op))
            else {
                panic!("expected AbortPinned");
            };
            assert_eq!(fault, fatal);
            assert_eq!(
                pm.state(),
                PmState::Pinned {
                    fault: TIMEOUT_UNQUIESCED,
                    reset_id,
                    fatal_after_reset: Some(fatal),
                }
            );
            assert!(pm.step(PmEvent::PowerOn).is_err());
            assert_eq!(
                pm.step(PmEvent::PlatformResetDone(reset_id)),
                Ok(PmAction::None)
            );
            assert_eq!(pm.state(), PmState::Failed(fatal));
            assert!(pm.step(PmEvent::PowerOn).is_err());
        }
    }

    #[test]
    fn fatal_then_power_off_failed_preserves_pin_and_rejects_stale_op_reset() {
        let fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };

        // Both PoweringOff and PowerCycling preserve PowerOffFailed's pin
        // obligation alongside a pending fatal fault.
        for use_cycle in [false, true] {
            let mut pm = Gv11bPm::new(1);
            boot(&mut pm);
            let op = if use_cycle {
                let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap()
                else {
                    panic!("expected PowerCycle");
                };
                op
            } else {
                pm.step(PmEvent::GoIdle).unwrap();
                let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
                    panic!("expected PowerOff");
                };
                op
            };

            assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
            let Ok(PmAction::AbortPinned { fault, reset_id }) =
                pm.step(PmEvent::PowerOffFailed(op))
            else {
                panic!("expected AbortPinned");
            };
            assert_ne!(op, reset_id);
            assert_eq!(fault, fatal);
            assert_eq!(
                pm.state(),
                PmState::Pinned {
                    fault: Fault::PowerOffFailed,
                    reset_id,
                    fatal_after_reset: Some(fatal),
                }
            );
            // Once PowerOffFailed(op) arrived first, PlatformResetDone(op) is
            // stale and rejected; only PlatformResetDone(reset_id) clears the pin.
            assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
            assert!(pm.step(PmEvent::PowerOn).is_err());
            assert_eq!(
                pm.step(PmEvent::PlatformResetDone(reset_id)),
                Ok(PmAction::None)
            );
            assert_eq!(pm.state(), PmState::Failed(fatal));
            assert!(pm.step(PmEvent::PowerOn).is_err());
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

    #[test]
    fn unquiesced_fatal_acr_pins_until_reset_while_quiesced_aborts() {
        let unquiesced_fatal = Fault::Acr {
            err: gv11b_acr::Error::InvalidWpr,
            gr_quiesced: false,
        };
        let quiesced_fatal = Fault::Acr {
            err: gv11b_acr::Error::InvalidWpr,
            gr_quiesced: true,
        };

        assert!(is_unquiesced(unquiesced_fatal));
        assert!(!is_unquiesced(quiesced_fatal));
        assert!(is_unquiesced(Fault::PowerOffFailed));
        assert!(is_unquiesced(Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: false,
        }));
        assert!(!is_unquiesced(Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        }));

        // Direct unquiesced fatal fault pins DMA until platform reset, then fails.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let Ok(PmAction::AbortPinned { fault, reset_id }) =
            pm.step(PmEvent::RuntimeFault(unquiesced_fatal))
        else {
            panic!("expected AbortPinned");
        };
        assert_eq!(fault, unquiesced_fatal);
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: unquiesced_fatal,
                reset_id,
                fatal_after_reset: Some(unquiesced_fatal),
            }
        );
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(unquiesced_fatal));
        assert!(pm.step(PmEvent::PowerOn).is_err());

        // Quiesced fatal fault aborts immediately without pinning DMA.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(quiesced_fatal)),
            Ok(PmAction::Abort(quiesced_fatal))
        );
        assert_eq!(pm.state(), PmState::Failed(quiesced_fatal));

        // Unquiesced fatal fault during PoweringOff also records a pin obligation.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(unquiesced_fatal)),
            Ok(PmAction::None)
        );
        let Ok(PmAction::AbortPinned { fault, reset_id }) = pm.step(PmEvent::PowerOffDone(op))
        else {
            panic!("expected AbortPinned");
        };
        assert_eq!(fault, unquiesced_fatal);
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: unquiesced_fatal,
                reset_id,
                fatal_after_reset: Some(unquiesced_fatal),
            }
        );
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(unquiesced_fatal));
    }

    #[test]
    fn fatal_fault_while_pinned_keeps_reset_id_and_fails_after_reset() {
        let quiesced_fatal = Fault::Acr {
            err: gv11b_acr::Error::InvalidWpr,
            gr_quiesced: true,
        };
        let second_fatal = Fault::Fb {
            err: gv11b_fb::Error::Alignment,
            quiesced: true,
        };

        let mut pm = Gv11bPm::new(2);
        boot(&mut pm);
        let reset_id = pinned(pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: TIMEOUT_UNQUIESCED,
                reset_id,
                fatal_after_reset: None,
            }
        );

        assert_eq!(
            pm.step(PmEvent::RuntimeFault(quiesced_fatal)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: Some(quiesced_fatal),
            })
        );
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: TIMEOUT_UNQUIESCED,
                reset_id,
                fatal_after_reset: Some(quiesced_fatal),
            }
        );

        // Additional fatal or non-fatal faults must not alter reset_id or the first fatal fault.
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(second_fatal)),
            Ok(PmAction::None)
        );
        assert!(pm.step(PmEvent::RuntimeFault(TIMEOUT)).is_err());
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: TIMEOUT_UNQUIESCED,
                reset_id,
                fatal_after_reset: Some(quiesced_fatal),
            }
        );

        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(quiesced_fatal));
        assert!(pm.step(PmEvent::PowerOn).is_err());
    }

    #[test]
    fn quiesced_replay_during_powering_off_recovers_on_refusal_and_clears_on_power_off() {
        // RailgateRefused with a pending replay fault triggers PowerCycle.
        let mut pm = Gv11bPm::new(2);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::RuntimeFault(TIMEOUT)), Ok(PmAction::None));
        assert_eq!(
            pm.state(),
            PmState::PoweringOff {
                op_id: op,
                pending_pin: None,
                pending_fatal: None,
                pending_replay: Some(TIMEOUT),
            }
        );
        let PmAction::PowerCycle(cycle_op) = pm.step(PmEvent::RailgateRefused(op)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_ne!(op, cycle_op);
        assert_eq!(pm.retries_left(), 1);
        assert_eq!(
            pm.state(),
            PmState::PowerCycling {
                op_id: cycle_op,
                fault: TIMEOUT,
                pending_pin: None,
                pending_fatal: None,
            }
        );
        assert_eq!(pm.step(PmEvent::PowerOffDone(cycle_op)), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Railgated);
        boot(&mut pm);
        assert_eq!(pm.retries_left(), 2);

        // With 0 retries left, RailgateRefused enters Exhausted with ResetRequired.
        let mut pm = Gv11bPm::new(0);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::RuntimeFault(TIMEOUT)), Ok(PmAction::None));
        let Ok(PmAction::ResetRequired { fault, reset_id }) = pm.step(PmEvent::RailgateRefused(op))
        else {
            panic!("expected ResetRequired");
        };
        assert_eq!(fault, TIMEOUT);
        assert_eq!(
            pm.state(),
            PmState::Exhausted {
                fault,
                reset_id,
                fatal_after_reset: None,
            }
        );
        // A mismatching reset or replay runtime fault is rejected while Exhausted.
        assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
        assert!(pm.step(PmEvent::RuntimeFault(TIMEOUT)).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Railgated);

        // PowerOffDone satisfies pending_replay via Railgated + boot without spending a retry.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::RuntimeFault(TIMEOUT)), Ok(PmAction::None));
        assert_eq!(pm.step(PmEvent::PowerOffDone(op)), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Railgated);
        assert_eq!(pm.retries_left(), 1);
        boot(&mut pm);

        // Pin/fatal obligations take precedence over pending_replay on RailgateRefused.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        pm.step(PmEvent::GoIdle).unwrap();
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::RuntimeFault(TIMEOUT)), Ok(PmAction::None));
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)),
            Ok(PmAction::None)
        );
        let reset_id = pinned(pm.step(PmEvent::RailgateRefused(op)));
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: TIMEOUT_UNQUIESCED,
                reset_id,
                fatal_after_reset: None,
            }
        );
        assert_eq!(pm.retries_left(), 1);
    }

    #[test]
    fn railgate_refused_returns_to_idle_and_busy_resumes_active() {
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        assert_eq!(pm.step(PmEvent::GoIdle), Ok(PmAction::None));
        let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::RailgateRefused(op)), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Idle);
        // Barrier lifts only once Busy transitions back to Active.
        assert_eq!(pm.step(PmEvent::Busy), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Active);
    }

    fn enter_exhausted() -> (Gv11bPm, u64, Fault) {
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(pm.step(PmEvent::PowerOffDone(op)), Ok(PmAction::None));
        pm.step(PmEvent::PowerOn).unwrap();
        let Ok(PmAction::ResetRequired { fault, reset_id }) =
            pm.step(PmEvent::StageFailed(Gv11bStage::Identify, TIMEOUT))
        else {
            panic!("expected ResetRequired");
        };
        assert_eq!(pm.retries_left(), 0);
        (pm, reset_id, fault)
    }

    #[test]
    fn fatal_fault_while_exhausted_keeps_reset_id_and_fails_after_reset() {
        let invalid_wpr = Fault::Acr {
            err: gv11b_acr::Error::InvalidWpr,
            gr_quiesced: true,
        };
        let unquiesced_fatal = Fault::Acr {
            err: gv11b_acr::Error::InvalidWpr,
            gr_quiesced: false,
        };
        let second_fatal = Fault::Fb {
            err: gv11b_fb::Error::Alignment,
            quiesced: true,
        };

        // Zero retry budget + refused railgate enters Exhausted; a fatal fault
        // reported before PlatformResetDone is retained and aborts to Failed.
        // An unquiesced fatal fault escalates to Pinned under the same reset_id.
        for fatal in [invalid_wpr, unquiesced_fatal] {
            let mut pm = Gv11bPm::new(0);
            boot(&mut pm);
            pm.step(PmEvent::GoIdle).unwrap();
            let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
                panic!("expected PowerOff");
            };
            assert_eq!(pm.step(PmEvent::RuntimeFault(TIMEOUT)), Ok(PmAction::None));
            let Ok(PmAction::ResetRequired { fault, reset_id }) =
                pm.step(PmEvent::RailgateRefused(op))
            else {
                panic!("expected ResetRequired");
            };
            assert_eq!(fault, TIMEOUT);
            assert_eq!(
                pm.state(),
                PmState::Exhausted {
                    fault,
                    reset_id,
                    fatal_after_reset: None,
                }
            );

            // Replay faults remain rejected while Exhausted.
            assert!(pm.step(PmEvent::RuntimeFault(TIMEOUT)).is_err());

            if is_unquiesced(fatal) {
                assert_eq!(
                    pm.step(PmEvent::RuntimeFault(fatal)),
                    Ok(PmAction::EscalateReset {
                        reset_id,
                        fatal: Some(fatal),
                    })
                );
                assert_eq!(
                    pm.state(),
                    PmState::Pinned {
                        fault: fatal,
                        reset_id,
                        fatal_after_reset: Some(fatal),
                    }
                );
            } else {
                assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
                assert_eq!(
                    pm.state(),
                    PmState::Exhausted {
                        fault,
                        reset_id,
                        fatal_after_reset: Some(fatal),
                    }
                );
            }

            // Later fatal or replay faults and stale/mismatching reset IDs do
            // not overwrite the first fatal fault or clear the pending reset.
            assert_eq!(
                pm.step(PmEvent::RuntimeFault(second_fatal)),
                Ok(PmAction::None)
            );
            assert!(pm.step(PmEvent::RuntimeFault(TIMEOUT)).is_err());
            assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
            assert!(pm
                .step(PmEvent::PlatformResetDone(reset_id.wrapping_add(1)))
                .is_err());
            assert!(pm.step(PmEvent::PowerOn).is_err());

            if is_unquiesced(fatal) {
                assert_eq!(
                    pm.state(),
                    PmState::Pinned {
                        fault: fatal,
                        reset_id,
                        fatal_after_reset: Some(fatal),
                    }
                );
                assert_eq!(
                    pm.step(PmEvent::PlatformResetDone(reset_id)),
                    Ok(PmAction::None)
                );
            } else {
                assert_eq!(
                    pm.state(),
                    PmState::Exhausted {
                        fault,
                        reset_id,
                        fatal_after_reset: Some(fatal),
                    }
                );
                assert_eq!(
                    pm.step(PmEvent::PlatformResetDone(reset_id)),
                    Ok(PmAction::Abort(fatal))
                );
            }
            assert_eq!(pm.state(), PmState::Failed(fatal));
            assert!(pm.step(PmEvent::PowerOn).is_err());
            assert!(pm.step(PmEvent::PlatformResetDone(reset_id)).is_err());
        }
    }

    #[test]
    fn pin_fault_while_exhausted_escalates_to_pinned_and_refills_on_reset() {
        let pin_fault = Fault::Acr {
            err: gv11b_acr::Error::HaltTimeoutUnquiesced(QuiesceFailure::ResetNotAsserted(0)),
            gr_quiesced: true,
        };
        let (mut pm, reset_id, _) = enter_exhausted();

        assert_eq!(
            pm.step(PmEvent::RuntimeFault(pin_fault)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: None,
            })
        );
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: pin_fault,
                reset_id,
                fatal_after_reset: None,
            }
        );
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Railgated);
        assert_eq!(pm.retries_left(), 1);
        boot(&mut pm);
    }

    #[test]
    fn quiesced_fatal_then_pin_while_exhausted_preserves_fatal_and_reset_id() {
        let fatal = Fault::Acr {
            err: gv11b_acr::Error::InvalidWpr,
            gr_quiesced: true,
        };
        let pin_fault = Fault::Acr {
            err: gv11b_acr::Error::HaltTimeoutUnquiesced(QuiesceFailure::ResetNotAsserted(0)),
            gr_quiesced: true,
        };
        let (mut pm, reset_id, replay_fault) = enter_exhausted();

        assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
        assert_eq!(
            pm.state(),
            PmState::Exhausted {
                fault: replay_fault,
                reset_id,
                fatal_after_reset: Some(fatal),
            }
        );
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(pin_fault)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: Some(fatal),
            })
        );
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: pin_fault,
                reset_id,
                fatal_after_reset: Some(fatal),
            }
        );
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(fatal));
        assert!(pm.step(PmEvent::PowerOn).is_err());
    }

    #[test]
    fn pin_then_fatal_after_exhausted_escalation_preserves_reset_id_and_fails() {
        let pin_fault = Fault::Acr {
            err: gv11b_acr::Error::HaltTimeoutUnquiesced(QuiesceFailure::ResetNotAsserted(0)),
            gr_quiesced: true,
        };
        let fatal = Fault::Acr {
            err: gv11b_acr::Error::InvalidWpr,
            gr_quiesced: true,
        };
        let (mut pm, reset_id, _) = enter_exhausted();

        assert_eq!(
            pm.step(PmEvent::RuntimeFault(pin_fault)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: None,
            })
        );
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(fatal)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: Some(fatal),
            })
        );
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: pin_fault,
                reset_id,
                fatal_after_reset: Some(fatal),
            }
        );
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(fatal));
        assert!(pm.step(PmEvent::PowerOn).is_err());
    }

    #[test]
    fn unquiesced_bringup_fault_pins_until_reset_while_quiesced_aborts() {
        let unquiesced_bringup = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: false,
        };
        let quiesced_bringup = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };

        // Active + unquiesced Bringup -> AbortPinned + Pinned(..., fatal_after_reset: Some(fault))
        // -> PlatformResetDone(reset_id) -> Failed(fault).
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let Ok(PmAction::AbortPinned { fault, reset_id }) =
            pm.step(PmEvent::RuntimeFault(unquiesced_bringup))
        else {
            panic!("expected AbortPinned");
        };
        assert_eq!(fault, unquiesced_bringup);
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: unquiesced_bringup,
                reset_id,
                fatal_after_reset: Some(unquiesced_bringup),
            }
        );
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(unquiesced_bringup));
        assert!(pm.step(PmEvent::PowerOn).is_err());

        // Active + quiesced Bringup -> Abort(fault) -> Failed(fault).
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(quiesced_bringup)),
            Ok(PmAction::Abort(quiesced_bringup))
        );
        assert_eq!(pm.state(), PmState::Failed(quiesced_bringup));
        assert!(pm.step(PmEvent::PowerOn).is_err());

        // Exhausted + unquiesced Bringup -> EscalateReset preserving reset_id
        // -> PlatformResetDone(reset_id) -> Failed(fault).
        let (mut pm, reset_id, _) = enter_exhausted();
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(unquiesced_bringup)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: Some(unquiesced_bringup),
            })
        );
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: unquiesced_bringup,
                reset_id,
                fatal_after_reset: Some(unquiesced_bringup),
            }
        );
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(unquiesced_bringup));
        assert!(pm.step(PmEvent::PowerOn).is_err());

        // PoweringOff and PowerCycling record both pending_pin and pending_fatal
        // for an unquiesced Bringup fault.
        for outcome in [PmEvent::PowerOffDone, PmEvent::RailgateRefused] {
            let mut pm = Gv11bPm::new(1);
            boot(&mut pm);
            pm.step(PmEvent::GoIdle).unwrap();
            let PmAction::PowerOff(op) = pm.step(PmEvent::Railgate).unwrap() else {
                panic!("expected PowerOff");
            };
            assert_eq!(
                pm.step(PmEvent::RuntimeFault(unquiesced_bringup)),
                Ok(PmAction::None)
            );
            assert_eq!(
                pm.state(),
                PmState::PoweringOff {
                    op_id: op,
                    pending_pin: Some(unquiesced_bringup),
                    pending_fatal: Some(unquiesced_bringup),
                    pending_replay: None,
                }
            );
            let Ok(PmAction::AbortPinned { fault, reset_id }) = pm.step(outcome(op)) else {
                panic!("expected AbortPinned");
            };
            assert_eq!(fault, unquiesced_bringup);
            assert_eq!(
                pm.state(),
                PmState::Pinned {
                    fault: unquiesced_bringup,
                    reset_id,
                    fatal_after_reset: Some(unquiesced_bringup),
                }
            );
            assert_eq!(
                pm.step(PmEvent::PlatformResetDone(reset_id)),
                Ok(PmAction::None)
            );
            assert_eq!(pm.state(), PmState::Failed(unquiesced_bringup));
        }

        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(unquiesced_bringup)),
            Ok(PmAction::None)
        );
        assert_eq!(
            pm.state(),
            PmState::PowerCycling {
                op_id: op,
                fault: TIMEOUT,
                pending_pin: Some(unquiesced_bringup),
                pending_fatal: Some(unquiesced_bringup),
            }
        );
        let Ok(PmAction::AbortPinned { fault, reset_id }) = pm.step(PmEvent::PowerOffDone(op))
        else {
            panic!("expected AbortPinned");
        };
        assert_eq!(fault, unquiesced_bringup);
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: unquiesced_bringup,
                reset_id,
                fatal_after_reset: Some(unquiesced_bringup),
            }
        );
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(unquiesced_bringup));
    }

    #[test]
    fn power_cycle_aborted_resolves_pending_obligations_without_extra_pin() {
        let quiesced_fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };
        let unquiesced_fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: false,
        };

        // Quiesced pending_fatal only -> PowerCycleAborted(op) -> Abort(fatal),
        // terminal Failed(fatal) without pinning or requesting a platform reset.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(quiesced_fatal)),
            Ok(PmAction::None)
        );
        assert_eq!(
            pm.step(PmEvent::PowerCycleAborted(op)),
            Ok(PmAction::Abort(quiesced_fatal))
        );
        assert_eq!(pm.state(), PmState::Failed(quiesced_fatal));
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert!(pm.step(PmEvent::PowerOffDone(op)).is_err());
        assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());

        // pending_pin only -> PowerCycleAborted(op) -> HoldPinned(reset_id) ->
        // PlatformResetDone(reset_id) -> Railgated.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)),
            Ok(PmAction::None)
        );
        let reset_id = pinned(pm.step(PmEvent::PowerCycleAborted(op)));
        assert_ne!(reset_id, op);
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: TIMEOUT_UNQUIESCED,
                reset_id,
                fatal_after_reset: None,
            }
        );
        assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Railgated);
        assert_eq!(pm.retries_left(), 1);

        // Unquiesced fatal -> PowerCycleAborted(op) -> AbortPinned ->
        // PlatformResetDone(reset_id) -> Failed(fatal).
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(unquiesced_fatal)),
            Ok(PmAction::None)
        );
        let Ok(PmAction::AbortPinned { fault, reset_id }) = pm.step(PmEvent::PowerCycleAborted(op))
        else {
            panic!("expected AbortPinned");
        };
        assert_ne!(reset_id, op);
        assert_eq!(fault, unquiesced_fatal);
        assert_eq!(
            pm.state(),
            PmState::Pinned {
                fault: unquiesced_fatal,
                reset_id,
                fatal_after_reset: Some(unquiesced_fatal),
            }
        );
        assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
        assert!(pm.step(PmEvent::PowerOn).is_err());
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(unquiesced_fatal));
        assert!(pm.step(PmEvent::PowerOn).is_err());

        // Both pin+fatal orderings -> PowerCycleAborted(op) -> AbortPinned ->
        // PlatformResetDone(reset_id) -> Failed(fatal).
        for (first, second) in [
            (quiesced_fatal, TIMEOUT_UNQUIESCED),
            (TIMEOUT_UNQUIESCED, quiesced_fatal),
        ] {
            let mut pm = Gv11bPm::new(1);
            boot(&mut pm);
            let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
                panic!("expected PowerCycle");
            };
            assert_eq!(pm.step(PmEvent::RuntimeFault(first)), Ok(PmAction::None));
            assert_eq!(pm.step(PmEvent::RuntimeFault(second)), Ok(PmAction::None));
            let Ok(PmAction::AbortPinned { fault, reset_id }) =
                pm.step(PmEvent::PowerCycleAborted(op))
            else {
                panic!("expected AbortPinned");
            };
            assert_ne!(reset_id, op);
            assert_eq!(fault, quiesced_fatal);
            assert_eq!(
                pm.state(),
                PmState::Pinned {
                    fault: TIMEOUT_UNQUIESCED,
                    reset_id,
                    fatal_after_reset: Some(quiesced_fatal),
                }
            );
            assert!(pm.step(PmEvent::PlatformResetDone(op)).is_err());
            assert!(pm.step(PmEvent::PowerOn).is_err());
            assert_eq!(
                pm.step(PmEvent::PlatformResetDone(reset_id)),
                Ok(PmAction::None)
            );
            assert_eq!(pm.state(), PmState::Failed(quiesced_fatal));
            assert!(pm.step(PmEvent::PowerOn).is_err());
        }
    }

    #[test]
    fn power_cycle_aborted_rejects_clean_stale_and_wrong_states() {
        // PowerCycling with pending_pin: None, pending_fatal: None rejects PowerCycleAborted
        // and rejects a stale op_id even once a pending fault is recorded.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        let PmAction::PowerCycle(op) = pm.step(PmEvent::RuntimeFault(TIMEOUT)).unwrap() else {
            panic!("expected PowerCycle");
        };
        let clean_state = pm.state();
        let err = pm.step(PmEvent::PowerCycleAborted(op)).unwrap_err();
        assert_eq!(err.state, clean_state);
        assert_eq!(pm.state(), clean_state);

        let fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };
        assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
        let pending_state = pm.state();
        let stale_id = op.wrapping_add(1);
        let err = pm.step(PmEvent::PowerCycleAborted(stale_id)).unwrap_err();
        assert_eq!(err.state, pending_state);
        assert_eq!(pm.state(), pending_state);

        // Non-PowerCycling states (Active, Idle, PoweringOff) reject PowerCycleAborted.
        let mut pm = Gv11bPm::new(1);
        boot(&mut pm);
        assert_eq!(pm.state(), PmState::Active);
        assert!(pm.step(PmEvent::PowerCycleAborted(1)).is_err());
        assert_eq!(pm.state(), PmState::Active);

        assert_eq!(pm.step(PmEvent::GoIdle), Ok(PmAction::None));
        assert_eq!(pm.state(), PmState::Idle);
        assert!(pm.step(PmEvent::PowerCycleAborted(1)).is_err());
        assert_eq!(pm.state(), PmState::Idle);

        let PmAction::PowerOff(off_op) = pm.step(PmEvent::Railgate).unwrap() else {
            panic!("expected PowerOff");
        };
        assert_eq!(pm.step(PmEvent::RuntimeFault(fatal)), Ok(PmAction::None));
        let off_state = pm.state();
        assert!(pm.step(PmEvent::PowerCycleAborted(off_op)).is_err());
        assert_eq!(pm.state(), off_state);
    }

    #[test]
    fn escalation_reuses_outstanding_reset_without_requesting_second_reset() {
        let pin_fault = Fault::Acr {
            err: gv11b_acr::Error::HaltTimeoutUnquiesced(QuiesceFailure::ResetNotAsserted(0)),
            gr_quiesced: true,
        };
        let unquiesced_fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: false,
        };
        let quiesced_fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };

        // Exhausted + pin-only -> EscalateReset { reset_id, fatal: None }.
        let (mut pm, reset_id, _) = enter_exhausted();
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(pin_fault)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: None,
            })
        );
        // Subsequent fatal from Pinned -> EscalateReset { reset_id, fatal: Some(fatal) }.
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(quiesced_fatal)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: Some(quiesced_fatal),
            })
        );
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(quiesced_fatal));

        // Exhausted + unquiesced fatal -> EscalateReset { reset_id, fatal: Some(fatal) }.
        let (mut pm, reset_id, _) = enter_exhausted();
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(unquiesced_fatal)),
            Ok(PmAction::EscalateReset {
                reset_id,
                fatal: Some(unquiesced_fatal),
            })
        );
        assert_eq!(
            pm.step(PmEvent::PlatformResetDone(reset_id)),
            Ok(PmAction::None)
        );
        assert_eq!(pm.state(), PmState::Failed(unquiesced_fatal));
    }

    #[test]
    fn episode_id_exhaustion_never_wraps_or_accepts_zero_reset() {
        let quiesced_fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: true,
        };
        let unquiesced_fatal = Fault::Bringup {
            err: BringupError::UnalignedWpr,
            quiesced: false,
        };

        // 1. u64::MAX is minted once for Railgate, then subsequent Railgate
        // fails cleanly and a pin-only fault enters terminal IdExhausted { pin_dma: true }
        // without minting reset_id 0.
        let mut pm = Gv11bPm::new(1);
        pm.next_id = Some(u64::MAX);
        boot(&mut pm);
        assert_eq!(pm.step(PmEvent::GoIdle), Ok(PmAction::None));
        assert_eq!(pm.step(PmEvent::Railgate), Ok(PmAction::PowerOff(u64::MAX)));
        assert_eq!(pm.next_id, None);
        assert_eq!(pm.step(PmEvent::PowerOffDone(u64::MAX)), Ok(PmAction::None));
        boot(&mut pm);

        assert_eq!(pm.step(PmEvent::GoIdle), Ok(PmAction::None));
        let err = pm.step(PmEvent::Railgate).unwrap_err();
        assert_eq!(err.state, PmState::Idle);
        assert_eq!(pm.state(), PmState::Idle);

        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)),
            Ok(PmAction::IdExhausted {
                fault: TIMEOUT_UNQUIESCED,
                pin_dma: true,
            })
        );
        assert_eq!(
            pm.state(),
            PmState::IdExhausted {
                fault: TIMEOUT_UNQUIESCED,
                pin_dma: true,
            }
        );
        assert!(pm.step(PmEvent::PlatformResetDone(0)).is_err());
        assert!(pm.step(PmEvent::PlatformResetDone(1)).is_err());
        assert!(pm.step(PmEvent::PlatformResetDone(u64::MAX)).is_err());
        assert!(pm.step(PmEvent::RuntimeFault(quiesced_fatal)).is_err());
        assert!(pm.step(PmEvent::PowerOn).is_err());

        // 2. Unquiesced fatal fault (pin + fatal) after u64::MAX exhaustion
        // enters IdExhausted { fault: unquiesced_fatal, pin_dma: true }.
        let mut pm = Gv11bPm::new(1);
        pm.next_id = Some(u64::MAX);
        boot(&mut pm);
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT)),
            Ok(PmAction::PowerCycle(u64::MAX))
        );
        assert_eq!(pm.next_id, None);
        assert_eq!(pm.step(PmEvent::PowerOffDone(u64::MAX)), Ok(PmAction::None));
        boot(&mut pm);
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(unquiesced_fatal)),
            Ok(PmAction::IdExhausted {
                fault: unquiesced_fatal,
                pin_dma: true,
            })
        );
        assert_eq!(
            pm.state(),
            PmState::IdExhausted {
                fault: unquiesced_fatal,
                pin_dma: true,
            }
        );
        assert!(pm.step(PmEvent::PlatformResetDone(0)).is_err());
        assert!(pm.step(PmEvent::RuntimeFault(quiesced_fatal)).is_err());

        // 3. Exhausted counter on replay fault enters IdExhausted { pin_dma: false }
        // and prevents minting reset_id 0 or wrapped PowerCycle op_id.
        let mut pm = Gv11bPm::new(2);
        pm.next_id = Some(u64::MAX);
        boot(&mut pm);
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT)),
            Ok(PmAction::PowerCycle(u64::MAX))
        );
        assert_eq!(pm.next_id, None);
        assert_eq!(pm.step(PmEvent::PowerOffDone(u64::MAX)), Ok(PmAction::None));
        boot(&mut pm);
        assert_eq!(
            pm.step(PmEvent::RuntimeFault(TIMEOUT)),
            Ok(PmAction::IdExhausted {
                fault: TIMEOUT,
                pin_dma: false,
            })
        );
        assert_eq!(
            pm.state(),
            PmState::IdExhausted {
                fault: TIMEOUT,
                pin_dma: false,
            }
        );
        assert!(pm.step(PmEvent::PlatformResetDone(0)).is_err());
        assert!(pm.step(PmEvent::PlatformResetDone(1)).is_err());
        assert!(pm.step(PmEvent::RuntimeFault(TIMEOUT_UNQUIESCED)).is_err());
        assert!(pm.step(PmEvent::PowerOn).is_err());
    }
}
