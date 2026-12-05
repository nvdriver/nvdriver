//! GP104 acceptance and retirement inside an already owned scratch transaction.
//!
//! The transport is scoped to the same serialized owner for the entire call.

use core::ops::DerefMut;

use super::{
    gp104_scratch::{self, Phase, Scratch, ScratchIo},
    gp104_top_reservation::{AllocationBounds, Plan},
};
use crate::mmu::vram::{usable_bytes, Range};

const BOOT0: u32 = 0x1340_00a1;
const POST: u32 = 2;
const CSTATUS: u32 = 0x208;
const SEC2_HALTED: u32 = 0x10;
const SEC2_CONTEXT_BUSY: u32 = 0x7000;
const SEC2_INSTANCE_VRAM: u32 = 0x4000_0000;
const WPR_GRANULE: u64 = 0x20_000;
const PAGE: u64 = 0x1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Admission {
    pub boot0: u32,
    pub post: u32,
    pub cstatus: u32,
    pub bounds: AllocationBounds,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Layout {
    pub wpr: Range,
    pub shadow: Range,
    pub hs_image: Range,
    pub sec2_tables: Range,
    pub sec2_instance: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sec2 {
    pub cpuctl: u32,
    pub mailbox0: u32,
    pub mailbox1: u32,
    pub instance: u32,
    pub context_state: u32,
}

impl Sec2 {
    fn detached(self) -> bool {
        self.cpuctl == SEC2_HALTED
            && self.instance == 0
            && sane_word(self.context_state)
            && self.context_state & SEC2_CONTEXT_BUSY == 0
    }
}

pub trait AcrIo<Owner>: ScratchIo<Owner> {
    /// Confirm the actual reservation is registered for this lease, with no
    /// previous intersecting allocation or mapping. Report the enforced
    /// LiveEngine, RM VideoRegion and UVM/PMA ceilings, not planned values.
    fn admission(&mut self, reservation: Range) -> Result<Admission, i32>;

    /// Read live SEC2 CPUCTL (0x87100), MAILBOX0/1 (0x87040/0x87044),
    /// INSTANCE (0x87054), and context STATE (0x870dc).
    fn sec2(&mut self) -> Result<Sec2, i32>;

    /// One fresh sample of selectors 2..5 of WPR_INFO (0x100cd4), with the
    /// original selector restored and checked before returning.
    fn wpr(&mut self) -> Result<[u32; 4], i32>;

    /// Execute only the signed GP104 SEC2 path using the supplied ranges.
    /// Return the executed status after completion, or an I/O/timeout error.
    fn load_signed_sec2(&mut self, layout: Layout) -> Result<u32, i32>;

    /// Run the board-specific signed retirement path. Its return code alone
    /// does not prove that WPR was cleared or that SEC2/PTE references are gone.
    fn retire_signed(&mut self, layout: Layout) -> Result<(), i32>;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Admission = 1,
    WprBeforeLoad = 2,
    Sec2BeforeLoad = 3,
    Sec2Load = 4,
    Sec2Completion = 5,
    WprAfterLoad = 6,
    SignedRetirement = 7,
    WprAfterRetirement = 8,
    VerifyDetach = 9,
    RestoreScratch = 10,
    VerifyRelease = 11,
    FecsAdmission = 12,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cause {
    ScratchPhase(Phase),
    WrongOwner,
    Bounds,
    Transport(i32),
    FirmwareStatus(u32),
    Sec2(Sec2),
    WprUnstable,
    WprInvalid,
    WprProtection,
    Scratch(gp104_scratch::Error),
    BootstrapUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Failure {
    pub stage: Stage,
    pub cause: Cause,
}

impl Stage {
    const fn fail(self, cause: Cause) -> Failure {
        Failure { stage: self, cause }
    }

    fn io<T>(self, result: Result<T, i32>) -> Result<T, Failure> {
        result.map_err(|error| self.fail(Cause::Transport(error)))
    }
}

fn inside(inner: Range, outer: Range) -> bool {
    inner.start < inner.end && inner.start >= outer.start && inner.end <= outer.end
}

impl Layout {
    pub(super) fn fits(self, scratch: Range) -> bool {
        let spans = [
            (self.wpr, WPR_GRANULE),
            (self.shadow, WPR_GRANULE),
            (self.hs_image, 4),
            (self.sec2_tables, PAGE),
        ];
        for (index, (span, alignment)) in spans.into_iter().enumerate() {
            if !inside(span, scratch)
                || span.start % alignment != 0
                || span.end % alignment != 0
                || spans[..index]
                    .iter()
                    .any(|(other, _)| span.start < other.end && other.start < span.end)
            {
                return false;
            }
        }
        self.wpr.end - self.wpr.start == self.shadow.end - self.shadow.start
            && self.sec2_instance != 0
            && self.sec2_instance < 1 << 40
            && self.sec2_instance.is_multiple_of(PAGE)
            && inside(
                Range {
                    start: self.sec2_instance,
                    end: self.sec2_instance + PAGE,
                },
                self.sec2_tables,
            )
    }

    pub(super) fn instance_word(self) -> u32 {
        (self.sec2_instance >> 12) as u32 | SEC2_INSTANCE_VRAM
    }
}

fn sane_word(word: u32) -> bool {
    word != u32::MAX && word >> 20 != 0xbad
}

fn stable_wpr<Owner>(
    io: &mut impl AcrIo<Owner>,
    stage: Stage,
) -> Result<[Option<Range>; 2], Failure> {
    let words = stage.io(io.wpr())?;
    if words != stage.io(io.wpr())? {
        return Err(stage.fail(Cause::WprUnstable));
    }
    decode_wpr(words).map_err(|cause| stage.fail(cause))
}

fn decode_wpr(words: [u32; 4]) -> Result<[Option<Range>; 2], Cause> {
    let mut regions = [None; 2];
    for (index, pair) in words.as_chunks::<2>().0.iter().enumerate() {
        let selector = 2 + index as u32 * 2;
        if pair[0] & 15 != selector
            || pair[1] & 15 != selector + 1
            || pair.iter().any(|&word| !sane_word(word))
        {
            return Err(Cause::WprInvalid);
        }
        // Same address encoding as acr_wpr_region::read_region. A reversed
        // interval is disabled; zero LO alone does not establish that.
        let start = u64::from(pair[0] >> 4) << 12;
        let high = u64::from(pair[1] >> 4) << 12;
        if start <= high {
            let end = high + WPR_GRANULE;
            if end > usable_bytes(CSTATUS) {
                return Err(Cause::WprInvalid);
            }
            regions[index] = Some(Range { start, end });
        }
    }
    Ok(regions)
}

/// Revalidate protection using a fresh, transport-verified WPR sample.
pub fn matches_held_wpr(words: [u32; 4], accepted: AcceptedLoad) -> bool {
    decode_wpr(words) == Ok([Some(accepted.wpr), None])
}

fn check_owner<Owner, S: DerefMut<Target = [u32]>>(
    scratch: &Scratch<Owner, S>,
    io: &impl AcrIo<Owner>,
    stage: Stage,
) -> Result<(), Failure> {
    if !scratch.matches_session(io) {
        return Err(stage.fail(Cause::WrongOwner));
    }
    Ok(())
}

fn require_sec2_detached<Owner>(io: &mut impl AcrIo<Owner>, stage: Stage) -> Result<(), Failure> {
    let sec2 = stage.io(io.sec2())?;
    if !sec2.detached() {
        return Err(stage.fail(Cause::Sec2(sec2)));
    }
    Ok(())
}

fn require_reservation<Owner>(
    io: &mut impl AcrIo<Owner>,
    plan: Plan,
    stage: Stage,
) -> Result<(), Failure> {
    let admitted = stage.io(io.admission(plan.scratch()))?;
    if (admitted.boot0, admitted.post, admitted.cstatus) != (BOOT0, POST, CSTATUS)
        || plan.scratch().end > usable_bytes(CSTATUS)
        || !plan.excludes(admitted.bounds)
    {
        return Err(stage.fail(Cause::Bounds));
    }
    Ok(())
}

fn require_loaded_sec2<Owner>(
    io: &mut impl AcrIo<Owner>,
    layout: Layout,
    stage: Stage,
) -> Result<Sec2, Failure> {
    let sec2 = stage.io(io.sec2())?;
    // The verified GP104 capture used the exact HALTED readback and two
    // zero mailboxes. A stale HALTED read alone cannot establish completion.
    if sec2.cpuctl != SEC2_HALTED
        || sec2.mailbox0 != 0
        || sec2.mailbox1 != 0
        || sec2.instance != layout.instance_word()
        || !sane_word(sec2.context_state)
        || sec2.context_state & SEC2_CONTEXT_BUSY != 0
    {
        return Err(stage.fail(Cause::Sec2(sec2)));
    }
    Ok(sec2)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AcceptedLoad {
    pub sec2: Sec2,
    pub wpr: Range,
    pub fecs_block: Failure,
}

/// Keeps the accepted, still protected image on the same scratch transaction.
/// Dropping the handle leaves the scratch protected. Retirement consumes
/// the handle and may release the scratch only after all detach checks.
#[must_use]
pub struct HeldAcr<'a, Owner, S> {
    scratch: &'a mut Scratch<Owner, S>,
    plan: Plan,
    layout: Layout,
    accepted: AcceptedLoad,
}

impl<Owner, S: DerefMut<Target = [u32]>> HeldAcr<'_, Owner, S> {
    pub fn accepted(&self) -> AcceptedLoad {
        self.accepted
    }

    pub fn retire(self, io: &mut impl AcrIo<Owner>) -> Result<(), Failure> {
        let result = retire(self.scratch, self.plan, self.layout, io);
        if result.is_err() {
            self.scratch.quarantine();
        }
        result
    }
}

/// Check the archived direct-bind preconditions before touching any scratch payload.
pub fn verify_before_staging<Owner, S: DerefMut<Target = [u32]>>(
    scratch: &Scratch<Owner, S>,
    plan: Plan,
    layout: Layout,
    io: &mut impl AcrIo<Owner>,
) -> Result<(), Failure> {
    if scratch.phase() != Phase::Captured {
        return Err(Stage::Admission.fail(Cause::ScratchPhase(scratch.phase())));
    }
    verify_load_inputs(scratch, plan, layout, io)
}

fn verify_load_inputs<Owner, S: DerefMut<Target = [u32]>>(
    scratch: &Scratch<Owner, S>,
    plan: Plan,
    layout: Layout,
    io: &mut impl AcrIo<Owner>,
) -> Result<(), Failure> {
    use Stage::*;
    check_owner(scratch, io, Admission)?;
    require_reservation(io, plan, Admission)?;
    if !inside(scratch.span(), plan.scratch()) || !layout.fits(scratch.span()) {
        return Err(Admission.fail(Cause::Bounds));
    }
    if stable_wpr(io, WprBeforeLoad)? != [None, None] {
        return Err(WprBeforeLoad.fail(Cause::WprProtection));
    }
    check_owner(scratch, io, Sec2BeforeLoad)?;
    require_sec2_detached(io, Sec2BeforeLoad)
}

/// Confirm the signed load and keep its active WPR and backing intact.
pub fn accept_load<'a, Owner, S: DerefMut<Target = [u32]>>(
    scratch: &'a mut Scratch<Owner, S>,
    plan: Plan,
    layout: Layout,
    io: &mut impl AcrIo<Owner>,
) -> Result<HeldAcr<'a, Owner, S>, Failure> {
    if scratch.phase() != Phase::Staged {
        return Err(Stage::Admission.fail(Cause::ScratchPhase(scratch.phase())));
    }
    let accepted = match load(scratch, plan, layout, io) {
        Ok(accepted) => accepted,
        Err(failure) => {
            scratch.quarantine();
            return Err(failure);
        }
    };
    // Signed Load leaves the WPR live. Retain the backing for bootstrap
    // or teardown, independently of whether retirement is available.
    scratch.retain_protected();
    Ok(HeldAcr {
        scratch,
        plan,
        layout,
        accepted,
    })
}

fn load<Owner, S: DerefMut<Target = [u32]>>(
    scratch: &mut Scratch<Owner, S>,
    plan: Plan,
    layout: Layout,
    io: &mut impl AcrIo<Owner>,
) -> Result<AcceptedLoad, Failure> {
    use Stage::*;

    verify_load_inputs(scratch, plan, layout, io)?;
    check_owner(scratch, io, Sec2Load)?;
    let status = Sec2Load.io(io.load_signed_sec2(layout))?;
    if status != 0 {
        return Err(Sec2Load.fail(Cause::FirmwareStatus(status)));
    }
    check_owner(scratch, io, Sec2Completion)?;
    let sec2 = require_loaded_sec2(io, layout, Sec2Completion)?;
    if stable_wpr(io, WprAfterLoad)? != [Some(layout.wpr), None] {
        return Err(WprAfterLoad.fail(Cause::WprProtection));
    }
    check_owner(scratch, io, WprAfterLoad)?;

    Ok(AcceptedLoad {
        sec2,
        wpr: layout.wpr,
        fecs_block: FecsAdmission.fail(Cause::BootstrapUnavailable),
    })
}

fn retire<Owner, S: DerefMut<Target = [u32]>>(
    scratch: &mut Scratch<Owner, S>,
    plan: Plan,
    layout: Layout,
    io: &mut impl AcrIo<Owner>,
) -> Result<(), Failure> {
    use Stage::*;

    check_owner(scratch, io, SignedRetirement)?;
    require_reservation(io, plan, SignedRetirement)?;
    require_loaded_sec2(io, layout, SignedRetirement)?;
    if stable_wpr(io, SignedRetirement)? != [Some(layout.wpr), None] {
        return Err(SignedRetirement.fail(Cause::WprProtection));
    }
    SignedRetirement.io(io.retire_signed(layout))?;
    check_owner(scratch, io, WprAfterRetirement)?;
    if stable_wpr(io, WprAfterRetirement)? != [None, None] {
        return Err(WprAfterRetirement.fail(Cause::WprProtection));
    }
    check_owner(scratch, io, VerifyDetach)?;
    require_reservation(io, plan, VerifyDetach)?;
    require_sec2_detached(io, VerifyDetach)?;
    scratch.protection_cleared();
    scratch
        .restore(io)
        .map_err(|error| RestoreScratch.fail(Cause::Scratch(error)))?;
    check_owner(scratch, io, VerifyRelease)?;
    require_reservation(io, plan, VerifyRelease)?;
    require_sec2_detached(io, VerifyRelease)?;
    VerifyRelease.io(io.verify_detached())?;
    if stable_wpr(io, VerifyRelease)? != [None, None] {
        return Err(VerifyRelease.fail(Cause::WprProtection));
    }
    check_owner(scratch, io, VerifyRelease)
}

/// Accept one signed load, then retire it. Success requires disabled WPR,
/// verified detach and readback of all original scratch words. The caller
/// still owns the allocator reservation and decides when to unpublish it.
/// This stage grants no FECS or runtime authorization.
pub fn accept_and_retire<Owner, S: DerefMut<Target = [u32]>>(
    scratch: &mut Scratch<Owner, S>,
    plan: Plan,
    layout: Layout,
    io: &mut impl AcrIo<Owner>,
) -> Result<(), Failure> {
    accept_load(scratch, plan, layout, io)?.retire(io)
}

#[cfg(test)]
#[path = "gp104_acr_gate_tests.rs"]
mod tests;
