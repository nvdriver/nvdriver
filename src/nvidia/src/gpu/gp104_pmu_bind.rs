//! Bind-only GP104 leaf. The seven-page layout and PMU handshake come from
//! the archived db720ba stage-17 P104 bind. The caller pins its snapshot and
//! all mapped VRAM before entering. No Falcon start or detach is performed.

use super::{
    gp104_pmu, gp104_sec2_bound as sec2, nvdec_hs_run as flcn, pmu_bar2, pmu_ls_start as pmu,
    registers::RegisterIo,
};
use crate::{
    mmu::{bar2_setup::directory_pointer, ramin, vram::Range},
    uvm::{mmu_v2, va_space::Protection},
};
use nv_rs_abi::NvStatus;

const PAGE: u64 = 4096;
const LIMIT: u64 = 1 << 40;
pub const TABLE_BYTES: u64 = 7 * PAGE;
const FBQ_BYTES: u64 = gp104_pmu::SURFACE_BYTES as u64;
const FBQ_MAPPED: u64 = FBQ_BYTES.div_ceil(PAGE) * PAGE;
const PMU_CTX_REQUEST: u32 = pmu::PMU_BASE + 0x54;
const PMU_IRQ_STATUS: u32 = pmu::PMU_BASE + 0x08;
const POLLS: usize = 1000;
/// Completion budget after CTXACK. Separate from `POLLS` so a request accepted on the final
/// readiness poll is not charged double for the acknowledgement it never had to wait for.
const COMPLETION_POLLS: usize = 1000;
const CPUCTL_RESET_STATE: u32 = 0x20;
const CPUCTL_HALTED_ALIAS: u32 = flcn::CPUCTL_HALTED | flcn::CPUCTL_ALIAS_EN;
const INSTANCE_PENDING: u32 = 1 << 31;
const STOCK_PENDING_STATE: u32 = 0x008e_d03d;
const STOCK_PHASE5_IDLESTATE: u32 = 0x81;
const PMU_SCTL: u32 = pmu::PMU_BASE + 0x240;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResetPolicy {
    Existing,
    PreserveAcrState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Placement {
    start: u64,
}

impl Placement {
    pub fn from_reservation(reserved: Range) -> Option<Self> {
        let sec2 = sec2::CAPTURE_LAYOUT;
        let instance_end = sec2.sec2_instance.checked_add(PAGE)?;
        let blocked = [
            sec2.wpr,
            sec2.shadow,
            sec2.hs_image,
            sec2.sec2_tables,
            Range {
                start: sec2.sec2_instance,
                end: instance_end,
            },
        ];
        let end = sec2.wpr.start;
        let start = end.checked_sub(TABLE_BYTES + FBQ_MAPPED)?;
        if reserved.start == 0
            || (reserved.start | reserved.end | start | end) & (PAGE - 1) != 0
            || reserved.end > LIMIT
            || start < reserved.start
            || end > reserved.end
            || blocked.into_iter().any(|span| {
                span.start >= span.end
                    || span.start < reserved.start
                    || span.end > reserved.end
                    || (start < span.end && span.start < end)
            })
        {
            return None;
        }
        Some(Self { start })
    }

    pub const fn tables(self) -> Range {
        Range {
            start: self.start,
            end: self.start + TABLE_BYTES,
        }
    }

    pub const fn fbq(self) -> Range {
        let start = self.tables().end;
        Range {
            start,
            end: start + FBQ_MAPPED,
        }
    }

    /// Prepare the primary FBQ only. _nv052584rm uses the framebuffer
    /// address from the memory descriptor, not the PMU virtual address.
    /// The page rounding is private padding, outside the firmware length.
    pub fn compose_primary_fbq(self, words: &mut [u32]) -> Result<(), NvStatus> {
        if words.len() as u64 != FBQ_MAPPED / 4 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        for word in &mut *words {
            *word = core::hint::black_box(0);
        }
        let offset = pmu_bar2::SURFACE_ADDRESS_OFFSET as usize / 4;
        let address = self.fbq().start;
        words[offset] = address as u32;
        words[offset + 1] = (address >> 32) as u32;
        Ok(())
    }

    pub const fn root(self) -> u64 {
        self.start + PAGE
    }

    pub const fn instance(self) -> u32 {
        pmu::instance_word(self.start)
    }

    /// The table image maps only the FBQ, rounded out to full 4 KiB pages.
    /// GPU VA starts at the same address as the captured bind-only path.
    pub fn compose(self, words: &mut [u32]) -> Result<(), NvStatus> {
        if words.len() as u64 != TABLE_BYTES / 4 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let pdb = ramin::encode_pdb(
            Some(ramin::RootDescriptor {
                dma_address: self.root(),
                aperture: ramin::Aperture::Video,
                volatile: false,
            }),
            ramin::Target::Base,
            false,
            ramin::BaseFeatures {
                version2: true,
                big_page_64k: true,
            },
        )
        .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        for word in &mut *words {
            *word = core::hint::black_box(0);
        }
        let mut store = |at: u64, value: u64| {
            let at = at as usize / 4;
            words[at] = value as u32;
            words[at + 1] = (value >> 32) as u32;
        };
        store(
            0x200,
            u64::from(pdb.low.value) | (u64::from(pdb.high.value) << 32),
        );
        store(0x208, pmu_bar2::VA_LIMIT);
        for page in 1..=3 {
            store(
                page * PAGE,
                directory_pointer(self.start + (page + 1) * PAGE),
            );
        }
        for leaf in 0..2 {
            let entry = pmu_bar2::VA_START / 0x20_0000 + leaf;
            store(
                4 * PAGE + 16 * entry + 8,
                directory_pointer(self.start + (5 + leaf) * PAGE),
            );
        }
        for page in 0..FBQ_MAPPED / PAGE {
            let physical = self.fbq().start + page * PAGE;
            let pte = mmu_v2::make_pte_4k(physical, true, Protection::ReadWriteAtomic, true);
            if pte != (physical >> 4) | 1 {
                return Err(pmu::INVALID_STATE);
            }
            store(5 * PAGE + page * 8, pte);
        }
        Ok(())
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Admission = 1,
    Reset = 2,
    Flush = 3,
    Bind = 4,
    Readback = 5,
    StockItfen = 6,
    StockAfterItfen = 7,
    StockDebug = 8,
    StockAfterDebug = 9,
    StockInstance = 10,
    StockAfterInstance = 11,
    StockWaitRequest = 12,
    StockBeforeAck = 13,
    StockAck = 14,
    StockWaitComplete = 15,
    StockBeforeIrqClear = 16,
    StockIrqClear = 17,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Failure {
    pub stage: Stage,
    pub status: NvStatus,
    pub pre_ack: Option<PreAckSample>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum PreAckCause {
    Incomplete = 0,
    Transport = 1,
    Unavailable = 2,
    Predicate = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreAckSample {
    pub cause: PreAckCause,
    /// The failed field, one-based. Zero means no hard failure.
    pub failed: u32,
    pub attempted: u32,
    pub valid: u32,
    pub missing: u32,
    pub values: [u32; 12],
}

impl PreAckSample {
    fn new() -> Self {
        Self {
            cause: PreAckCause::Incomplete,
            failed: 0,
            attempted: 0,
            valid: 0,
            missing: 0,
            values: [u32::MAX; 12],
        }
    }
}

#[derive(Clone, Copy)]
#[repr(usize)]
enum AckField {
    Control,
    Security,
    Boot,
    Idle,
    Dma,
    Reset,
    Request,
    Attached,
    Instance,
    Irq,
    Done,
    State,
}

const ACK_REGS: [u32; 12] = [
    pmu::CPUCTL,
    PMU_SCTL,
    pmu::BOOTVEC,
    pmu::IDLESTATE,
    pmu::DMACTL,
    pmu::ENGINE_RESET,
    PMU_CTX_REQUEST,
    pmu::REG_10A050,
    pmu::INSTANCE,
    PMU_IRQ_STATUS,
    pmu::BIND_DONE,
    pmu::BIND_STATE,
];

struct BindChecks<'a, I> {
    io: &'a mut I,
    sample: Option<&'a mut PreAckSample>,
}

impl<I: RegisterIo> BindChecks<'_, I> {
    fn failure(&mut self, field: AckField, cause: PreAckCause) {
        if let Some(sample) = self.sample.as_mut() {
            sample.failed = field as u32 + 1;
            sample.cause = cause;
        }
    }

    fn read(&mut self, field: AckField) -> Result<u32, NvStatus> {
        let index = field as usize;
        if let Some(sample) = self.sample.as_mut() {
            sample.attempted |= 1 << index;
        }
        let value = match self.io.read32(ACK_REGS[index]) {
            Ok(value) => value,
            Err(status) => {
                self.failure(field, PreAckCause::Transport);
                return Err(status);
            }
        };
        if let Some(sample) = self.sample.as_mut() {
            sample.values[index] = value;
        }
        if !valid_word(value) {
            self.failure(field, PreAckCause::Unavailable);
            return Err(pmu::INVALID_STATE);
        }
        if let Some(sample) = self.sample.as_mut() {
            sample.valid |= 1 << index;
        }
        Ok(value)
    }

    fn require(&mut self, field: AckField, condition: bool) -> Result<(), NvStatus> {
        if !condition {
            self.failure(field, PreAckCause::Predicate);
        }
        require(condition)
    }

    fn check(&mut self, field: AckField, accept: impl FnOnce(u32) -> bool) -> Result<(), NvStatus> {
        let value = self.read(field)?;
        self.require(field, accept(value))
    }
}

fn valid_word(value: u32) -> bool {
    value != u32::MAX && value >> 20 != 0xbad
}

fn read(io: &mut impl RegisterIo, reg: u32) -> Result<u32, NvStatus> {
    let value = io.read32(reg)?;
    if !valid_word(value) {
        Err(pmu::INVALID_STATE)
    } else {
        Ok(value)
    }
}

fn require(condition: bool) -> Result<(), NvStatus> {
    if condition {
        Ok(())
    } else {
        Err(pmu::INVALID_STATE)
    }
}

fn unbound(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    require(
        read(io, pmu::REG_10A050)? == 0
            && read(io, PMU_CTX_REQUEST)? == 0
            && read(io, pmu::INSTANCE)? == 0,
    )?;
    let irq = read(io, PMU_IRQ_STATUS)?;
    require(irq & pmu::IRQ_CONTEXT_SWITCH == 0)?;
    Ok(irq)
}

fn stopped(io: &mut impl RegisterIo, allow_reset_state: bool) -> Result<(), NvStatus> {
    let control = read(io, pmu::CPUCTL)?;
    require(
        (control == flcn::CPUCTL_HALTED || (allow_reset_state && control == CPUCTL_RESET_STATE))
            && read(io, pmu::IDLESTATE)? & 0xffff == 0
            && read(io, pmu::DMACTL)? & 6 == 0,
    )
}

fn reset_ready(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    require(read(io, pmu::ENGINE_RESET_STATUS)? & 0x10 != 0)?;
    let saved = read(io, pmu::ENGINE_RESET)?;
    require(saved & 1 == 0)?;
    Ok(saved)
}

fn admission(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let irq = unbound(io)?;
    let control = read(io, pmu::CPUCTL)?;
    require(
        matches!(
            control,
            flcn::CPUCTL_HALTED | CPUCTL_RESET_STATE | CPUCTL_HALTED_ALIAS
        ) && read(io, pmu::IDLESTATE)? & 0xffff == 0
            && (control == CPUCTL_RESET_STATE || read(io, pmu::DMACTL)? & 6 == 0),
    )?;
    if control == CPUCTL_HALTED_ALIAS {
        // The GP104 stock prestart read returned HALTED | ALIAS_EN.
        // Our private bind requires an empty IRQ state and a fresh reset
        // before it can use this entry state. Check readiness before staging.
        require(irq == 0)?;
        reset_ready(io)?;
    }
    Ok(control)
}

// The same preservation checks are used by admission, bind and the
// instrumented pre-ACK pass. A failure records the actual read, if enabled.
fn check_acr_state(
    checks: &mut BindChecks<'_, impl RegisterIo>,
    accept_idle: impl FnOnce(u32) -> bool,
) -> Result<u32, NvStatus> {
    checks.check(AckField::Control, |value| value == CPUCTL_HALTED_ALIAS)?;
    checks.check(AckField::Security, |value| value == 0x7021)?;
    checks.check(AckField::Boot, |value| value == 0x5e00)?;
    let idle = checks.read(AckField::Idle)?;
    checks.require(AckField::Idle, accept_idle(idle))?;
    checks.check(AckField::Dma, |value| value == 1)?;
    checks.check(AckField::Reset, |value| value == 0)?;
    Ok(idle)
}

fn preserved_acr_state(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    check_acr_state(&mut BindChecks { io, sample: None }, |idle| idle == 0).map(|_| ())
}

// The idle sample is provisional. If it is 0x81, the caller must
// prove the exact fresh phase-5 context in the same validation pass.
fn check_pending_acr_state(checks: &mut BindChecks<'_, impl RegisterIo>) -> Result<u32, NvStatus> {
    check_acr_state(checks, |idle| {
        matches!(idle, 0 | 1 | STOCK_PHASE5_IDLESTATE)
    })
}

fn admit(io: &mut impl RegisterIo, policy: ResetPolicy) -> Result<u32, NvStatus> {
    match policy {
        ResetPolicy::Existing => admission(io),
        ResetPolicy::PreserveAcrState => {
            require(unbound(io)? == 0)?;
            preserved_acr_state(io)?;
            Ok(CPUCTL_HALTED_ALIAS)
        }
    }
}

/// Read-only entry gate under the caller's private owner/POST/WPR proof.
pub fn inspect(io: &mut impl RegisterIo, policy: ResetPolicy) -> Result<(), NvStatus> {
    admit(io, policy).map(|_| ())
}

fn reset(
    io: &mut impl RegisterIo,
    delay: &mut impl FnMut(u32),
    allow_reset_state: bool,
) -> Result<(), NvStatus> {
    read(io, pmu::REG_1221FC)?;
    let saved = reset_ready(io)?;
    io.write32(pmu::ENGINE_RESET, saved | 1)?;
    require(read(io, pmu::ENGINE_RESET)? == saved | 1)?;
    delay(10);
    io.write32(pmu::ENGINE_RESET, saved)?;
    require(read(io, pmu::ENGINE_RESET)? == saved)?;
    for _ in 0..POLLS {
        if read(io, pmu::DMACTL)? & 6 == 0 {
            require(read(io, pmu::ENGINE_RESET)? == saved)?;
            // Archived GP104 reset produced plain HALTED. For the new alias
            // case require that state and do not accept lingering ALIAS_EN.
            return stopped(io, allow_reset_state);
        }
        delay(10);
    }
    Err(pmu::TIMEOUT)
}

fn bind_idle(
    io: &mut impl RegisterIo,
    word: u32,
    delay: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let itfen = read(io, pmu::ITFEN)?;
    let debug = read(io, pmu::DEBUG1)?;
    io.write32(pmu::ITFEN, itfen | 1)?;
    io.write32(pmu::DEBUG1, debug | 0x1_0000)?;
    io.write32(PMU_CTX_REQUEST, word)?;
    io.write32(pmu::INSTANCE, word)?;
    let mut acknowledged = false;
    for _ in 0..POLLS {
        require(read(io, PMU_CTX_REQUEST)? == word)?;
        let attached = read(io, pmu::REG_10A050)?;
        require(attached == 0 || attached == word)?;
        if attached == word {
            if read(io, PMU_IRQ_STATUS)? & pmu::IRQ_CONTEXT_SWITCH != 0 {
                io.write32(pmu::IRQSCLR, pmu::IRQ_CONTEXT_SWITCH)?;
            }
            return Ok(());
        }
        if !acknowledged && read(io, PMU_IRQ_STATUS)? & pmu::IRQ_CONTEXT_SWITCH != 0 {
            io.write32(pmu::CTXACK, 2)?;
            acknowledged = true;
        }
        delay(10);
    }
    Err(pmu::TIMEOUT)
}

fn stock_unattached(
    checks: &mut BindChecks<'_, impl RegisterIo>,
    word: u32,
    require_pending: bool,
) -> Result<(bool, bool), NvStatus> {
    let request = checks.read(AckField::Request)?;
    let attached = checks.read(AckField::Attached)?;
    let instance = checks.read(AckField::Instance)?;
    let irq = checks.read(AckField::Irq)?;
    checks.require(AckField::Request, request == 0 || request == word)?;
    checks.require(AckField::Attached, attached == 0)?;
    checks.require(
        AckField::Instance,
        instance == (word | INSTANCE_PENDING) || (!require_pending && instance == word),
    )?;
    checks.require(AckField::Irq, irq & !pmu::IRQ_CONTEXT_SWITCH == 0)?;
    Ok((request == word, irq == pmu::IRQ_CONTEXT_SWITCH))
}

fn stock_request_ready(
    checks: &mut BindChecks<'_, impl RegisterIo>,
    word: u32,
    before: u32,
    idle: u32,
) -> Result<bool, NvStatus> {
    let require_pending = idle == STOCK_PHASE5_IDLESTATE;
    let (owned_request, context_irq) = stock_unattached(checks, word, require_pending)?;
    checks.check(AckField::Done, |value| value == 0)?;
    let state = checks.read(AckField::State)?;
    checks.require(
        AckField::State,
        state == STOCK_PENDING_STATE || (state == before && state & 0x7002 == 0),
    )?;
    if let Some(sample) = checks.sample.as_mut() {
        sample.missing = u32::from(!owned_request)
            | (u32::from(!context_irq) << 1)
            | (u32::from(state != STOCK_PENDING_STATE) << 2);
    }
    let ready = owned_request && context_irq && state == STOCK_PENDING_STATE;
    checks.require(AckField::Idle, !require_pending || ready)?;
    Ok(ready)
}

fn stock_attached(io: &mut impl RegisterIo, word: u32) -> Result<(), NvStatus> {
    let request = read(io, PMU_CTX_REQUEST)?;
    require(
        (request == 0 || request == word)
            && read(io, pmu::REG_10A050)? == word
            && read(io, pmu::INSTANCE)? == word
            && read(io, PMU_IRQ_STATUS)? & !pmu::IRQ_CONTEXT_SWITCH == 0,
    )
}

// GP104 stock 580.178.04 trace lines 596185–596194. INSTANCE triggers
// the request. Observe phase 5 before ACK 2 and a fresh phase-0 completion
// before clearing the context IRQ. A repeated stock bind at 600957–600964
// saw a completed context already, which cannot authorize this first bind.
#[inline(never)]
fn bind_preserved(
    io: &mut impl RegisterIo,
    word: u32,
    stage: &mut Stage,
    pre_ack: &mut Option<PreAckSample>,
    delay: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    *stage = Stage::StockItfen;
    let itfen = read(io, pmu::ITFEN)?;
    io.write32(pmu::ITFEN, itfen | 1)?;
    *stage = Stage::StockAfterItfen;
    preserved_acr_state(io)?;
    require(unbound(io)? == 0)?;

    *stage = Stage::StockDebug;
    let debug = read(io, pmu::DEBUG1)?;
    io.write32(pmu::DEBUG1, debug | 0x1_0000)?;
    *stage = Stage::StockAfterDebug;
    preserved_acr_state(io)?;
    require(unbound(io)? == 0)?;

    // Neither phase 5 nor a foreign context may predate this INSTANCE write.
    let before = read(io, pmu::BIND_STATE)?;
    require((before >> 12) & 7 == 0)?;

    *stage = Stage::StockInstance;
    io.write32(pmu::INSTANCE, word)?;
    *stage = Stage::StockAfterInstance;
    let mut checks = BindChecks { io, sample: None };
    let idle = check_pending_acr_state(&mut checks)?;
    if idle == STOCK_PHASE5_IDLESTATE {
        stock_request_ready(&mut checks, word, before, idle)?;
    } else {
        stock_unattached(&mut checks, word, false)?;
    }

    *stage = Stage::StockWaitRequest;
    let mut acknowledged = false;
    for _ in 0..POLLS {
        if acknowledged {
            // A request that was accepted on the last readiness poll still needs its own
            // completion budget: exiting here would report a timeout for a bind the PMU has
            // already taken, and would leave the context IRQ uncleared.
            break;
        } else {
            // The owned request and its IRQ may appear in different reads.
            let mut checks = BindChecks { io, sample: None };
            let idle = check_pending_acr_state(&mut checks)?;
            if stock_request_ready(&mut checks, word, before, idle)? {
                *stage = Stage::StockBeforeAck;
                let mut checks = BindChecks {
                    io,
                    sample: Some(pre_ack.insert(PreAckSample::new())),
                };
                let idle = check_pending_acr_state(&mut checks)?;
                if stock_request_ready(&mut checks, word, before, idle)? {
                    *pre_ack = None;
                    *stage = Stage::StockAck;
                    io.write32(pmu::CTXACK, 2)?;
                    acknowledged = true;
                    *stage = Stage::StockWaitComplete;
                } else {
                    *stage = Stage::StockWaitRequest;
                }
            }
        }
        delay(10);
    }
    if !acknowledged {
        // Never accepted: no ACK was written, so the request can still time out cleanly.
        return Err(pmu::TIMEOUT);
    }
    // Accepted, so wait for completion on its own budget rather than the request's.
    for _ in 0..COMPLETION_POLLS {
        let state = read(io, pmu::BIND_STATE)?;
        let phase = (state >> 12) & 7;
        if state & 2 != 0 {
            require(phase == 0)?;
            *stage = Stage::StockBeforeIrqClear;
            preserved_acr_state(io)?;
            stock_attached(io, word)?;
            require(read(io, pmu::BIND_STATE)? & 0x7002 == 2)?;
            *stage = Stage::StockIrqClear;
            return io.write32(pmu::IRQSCLR, pmu::IRQ_CONTEXT_SWITCH);
        }
        require(phase != 2)?;
        delay(10);
    }
    Err(pmu::TIMEOUT)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum ResidencyPoint {
    Admitted = 1,
    ResetVerified = 2,
    NoLocalReset = 3,
    Bound = 4,
}

/// Passive observations only. Neither control state nor a boot vector is
/// evidence of authenticated code at that vector. Do not select an IMEM port.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResidencySample {
    pub valid: u32,
    pub values: [u32; 6],
}

impl ResidencySample {
    fn read(io: &mut impl RegisterIo) -> Self {
        let mut sample = Self {
            valid: 0,
            values: [u32::MAX; 6],
        };
        for (index, register) in [
            pmu::CPUCTL,
            PMU_SCTL,
            pmu::BOOTVEC,
            pmu::DMACTL,
            pmu::ENGINE_RESET,
            pmu::INSTANCE,
        ]
        .into_iter()
        .enumerate()
        {
            if let Ok(value) = read(io, register) {
                sample.valid |= 1 << index;
                sample.values[index] = value;
            }
        }
        sample
    }
}

/// The caller must retain the scratch before any MMIO write, including a
/// failed reset, flush or partial bind. Quiescence and the owner/POST/WPR
/// proofs must span this call. No recovery or release is implied on failure.
pub fn bind(
    io: &mut impl RegisterIo,
    placement: Placement,
    policy: ResetPolicy,
    mut delay: impl FnMut(u32),
    mut observe: Option<&mut dyn FnMut(ResidencyPoint, ResidencySample)>,
) -> Result<u32, Failure> {
    let mut stage = Stage::Admission;
    let mut pre_ack = None;
    let result = (|| {
        let control = admit(io, policy)?;
        let preserve = policy == ResetPolicy::PreserveAcrState;
        let allow_reset_state = control == CPUCTL_RESET_STATE;
        let reset_required = !preserve && control != flcn::CPUCTL_HALTED;
        if let Some(observer) = observe.as_mut() {
            observer(ResidencyPoint::Admitted, ResidencySample::read(io));
        }
        if reset_required {
            stage = Stage::Reset;
            reset(io, &mut delay, allow_reset_state)?;
        } else if !preserve {
            stopped(io, false)?;
        }
        if let Some(observer) = observe.as_mut() {
            let point = if reset_required {
                ResidencyPoint::ResetVerified
            } else {
                ResidencyPoint::NoLocalReset
            };
            observer(point, ResidencySample::read(io));
        }
        unbound(io)?;
        stage = Stage::Flush;
        sec2::flush(io, placement.root(), &mut || delay(1))?;
        let irq = unbound(io)?;
        if preserve {
            require(irq == 0)?;
            preserved_acr_state(io)?;
        } else {
            stopped(io, allow_reset_state)?;
        }
        stage = Stage::Bind;
        let word = placement.instance();
        if preserve {
            bind_preserved(io, word, &mut stage, &mut pre_ack, &mut delay)?;
        } else {
            bind_idle(io, word, &mut delay)?;
        }
        stage = Stage::Readback;
        require(read(io, pmu::REG_10A050)? == word)?;
        let request = read(io, PMU_CTX_REQUEST)?;
        require(
            (request == word || (preserve && request == 0))
                && read(io, pmu::INSTANCE)? == word
                && read(io, PMU_IRQ_STATUS)? & pmu::IRQ_CONTEXT_SWITCH == 0
                && read(io, pmu::ITFEN)? & 1 != 0
                && read(io, pmu::DEBUG1)? & 0x1_0000 != 0,
        )?;
        if preserve {
            require(read(io, PMU_IRQ_STATUS)? == 0 && read(io, pmu::BIND_STATE)? & 0x7002 == 2)?;
            preserved_acr_state(io)?;
        } else {
            stopped(io, allow_reset_state)?;
        }
        if let Some(observer) = observe {
            observer(ResidencyPoint::Bound, ResidencySample::read(io));
        }
        Ok(word)
    })();
    result.map_err(|status| Failure {
        stage,
        status,
        pre_ack: if stage == Stage::StockBeforeAck
            || (stage == Stage::StockWaitRequest && status == pmu::TIMEOUT)
        {
            pre_ack
        } else {
            None
        },
    })
}

#[cfg(test)]
#[path = "gp104_pmu_bind_tests.rs"]
mod tests;
