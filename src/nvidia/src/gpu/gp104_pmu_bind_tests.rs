extern crate std;

use super::*;
use crate::gpu::legacy_hal::mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL;
use std::{collections::BTreeMap, vec, vec::Vec};

const RESERVATION: Range = Range {
    start: 0x1_fc90_0000,
    end: 0x1_fd00_0000,
};

#[test]
fn placement_and_all_mapped_pages_exclude_the_exact_sec2_layout() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    assert_eq!(
        place.tables(),
        Range {
            start: 0x1_fcaf_1000,
            end: 0x1_fcaf_8000
        }
    );
    assert_eq!(
        place.fbq(),
        Range {
            start: 0x1_fcaf_8000,
            end: 0x1_fcd0_0000
        }
    );
    assert_eq!(place.instance(), 0x401f_caf1);
    let mut words = vec![u32::MAX; TABLE_BYTES as usize / 4];
    place.compose(&mut words).unwrap();
    let get = |byte: u64| {
        let index = byte as usize / 4;
        u64::from(words[index]) | (u64::from(words[index + 1]) << 32)
    };
    assert_eq!(get(0x208), pmu_bar2::VA_LIMIT);
    assert_eq!(get(PAGE), directory_pointer(place.root() + PAGE));
    assert_eq!(
        get(4 * PAGE + 16 * 32 + 8),
        directory_pointer(place.tables().start + 5 * PAGE)
    );
    assert_eq!(
        get(4 * PAGE + 16 * 33 + 8),
        directory_pointer(place.tables().start + 6 * PAGE)
    );
    for page in 0..FBQ_MAPPED / PAGE {
        assert_eq!(
            get(5 * PAGE + 8 * page),
            ((place.fbq().start + PAGE * page) >> 4) | 1
        );
    }
    assert_eq!(get(5 * PAGE + 8 * (FBQ_MAPPED / PAGE)), 0);
    assert_eq!(
        get(5 * PAGE + 0xff8),
        (((place.fbq().start + PAGE * 511) >> 4) | 1)
    );
    assert_eq!(get(6 * PAGE), (((place.fbq().start + PAGE * 512) >> 4) | 1));
    for bad in [
        Range {
            start: place.tables().start + PAGE,
            ..RESERVATION
        },
        Range {
            end: sec2::CAPTURE_LAYOUT.sec2_instance,
            ..RESERVATION
        },
        Range {
            start: RESERVATION.start + 1,
            ..RESERVATION
        },
        Range {
            end: u64::MAX,
            ..RESERVATION
        },
    ] {
        assert!(Placement::from_reservation(bad).is_none());
    }
}

#[test]
fn primary_surface_uses_the_physical_self_pointer_and_clears_all_queue_pages() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let mut words = vec![0xfeed_face; FBQ_MAPPED as usize / 4];
    let last = words.len() - 1;
    assert_eq!(
        place.compose_primary_fbq(&mut words[..last]),
        Err(NvStatus::INVALID_ARGUMENT),
    );
    assert!(words.iter().all(|word| *word == 0xfeed_face));
    place.compose_primary_fbq(&mut words).unwrap();
    let expected_at = 0x10600 / 4;
    assert_eq!(&words[expected_at..expected_at + 2], &[0xfcaf_8000, 1]);
    assert!(words[..expected_at].iter().all(|word| *word == 0));
    assert!(words[expected_at + 2..].iter().all(|word| *word == 0));
    assert_ne!(u64::from(words[expected_at]), pmu_bar2::VA_START);
}

struct Device {
    regs: BTreeMap<u32, u32>,
    writes: Vec<(u32, u32)>,
    no_ack: bool,
    stock_request: Option<u32>,
    stock_complete: bool,
    stock_pending_instance: bool,
    fail_write: Option<u32>,
    change_on_write: Option<(u32, u32, u32)>,
    reset_release: Option<(u32, u32)>,
    ignored_reset_write: Option<bool>,
}

impl Device {
    fn new() -> Self {
        Self {
            regs: [
                (pmu::CPUCTL, 0x20),
                (pmu::ENGINE_RESET_STATUS, 0x77),
                (NV_PFB_PRI_MMU_CTRL, 0x01_8000),
            ]
            .into(),
            writes: Vec::new(),
            no_ack: false,
            stock_request: None,
            stock_complete: true,
            stock_pending_instance: false,
            fail_write: None,
            change_on_write: None,
            reset_release: None,
            ignored_reset_write: None,
        }
    }

    fn apply_write_effect(&mut self, offset: u32) {
        if let Some((trigger, register, value)) = self.change_on_write {
            if offset == trigger {
                self.regs.insert(register, value);
            }
        }
    }

    fn halted_alias() -> Self {
        let mut io = Self::new();
        io.regs.insert(pmu::CPUCTL, CPUCTL_HALTED_ALIAS);
        io.regs.insert(pmu::DMACTL, 1);
        io
    }
}

impl RegisterIo for Device {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        Ok(*self.regs.get(&offset).unwrap_or(&0))
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        if offset == 0x70000 {
            self.apply_write_effect(offset);
            return Ok(());
        }
        if offset == pmu::ENGINE_RESET {
            let asserted = value & 1 != 0;
            if self.ignored_reset_write == Some(asserted) {
                return Ok(());
            }
            if !asserted {
                if let Some((control, dma)) = self.reset_release {
                    self.regs.insert(pmu::CPUCTL, control);
                    self.regs.insert(pmu::DMACTL, dma);
                }
            }
        }
        self.regs.insert(offset, value);
        if offset == pmu::INSTANCE && !self.no_ack {
            if let Some(state) = self.stock_request {
                self.regs.insert(pmu::BIND_STATE, state);
                self.regs.insert(PMU_CTX_REQUEST, value);
                self.regs.insert(PMU_IRQ_STATUS, pmu::IRQ_CONTEXT_SWITCH);
                if self.stock_pending_instance {
                    self.regs.insert(pmu::INSTANCE, value | INSTANCE_PENDING);
                }
            } else {
                self.regs.insert(PMU_IRQ_STATUS, pmu::IRQ_CONTEXT_SWITCH);
            }
        }
        if offset == pmu::CTXACK && value == 2 {
            if self.stock_request.is_none() {
                self.regs
                    .insert(pmu::REG_10A050, self.regs[&PMU_CTX_REQUEST]);
            } else if self.stock_complete {
                let instance = self.regs[&pmu::INSTANCE] & !INSTANCE_PENDING;
                self.regs.insert(pmu::INSTANCE, instance);
                self.regs.insert(pmu::REG_10A050, instance);
                self.regs.insert(pmu::BIND_STATE, 0x008e_003f);
                self.regs.insert(PMU_IRQ_STATUS, pmu::IRQ_CONTEXT_SWITCH);
            }
        }
        if offset == pmu::IRQSCLR {
            self.regs.insert(PMU_IRQ_STATUS, 0);
        }
        self.apply_write_effect(offset);
        if self.fail_write == Some(offset) {
            return Err(NvStatus(0xffff));
        }
        Ok(())
    }
}

#[test]
fn archived_gp104_bind_is_bounded_and_leaves_the_exact_instance_stopped() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let mut io = Device::new();
    assert_eq!(
        bind(&mut io, place, ResetPolicy::Existing, |_| {}, None),
        Ok(place.instance())
    );
    for (offset, value) in [
        (pmu::ENGINE_RESET, 1),
        (pmu::ENGINE_RESET, 0),
        (pmu::ITFEN, 1),
        (pmu::DEBUG1, 0x1_0000),
        (PMU_CTX_REQUEST, place.instance()),
        (pmu::INSTANCE, place.instance()),
        (pmu::CTXACK, 2),
        (pmu::IRQSCLR, pmu::IRQ_CONTEXT_SWITCH),
    ] {
        assert!(io.writes.contains(&(offset, value)));
    }
    assert!(!io
        .writes
        .iter()
        .any(|&(reg, _)| [pmu::CPUCTL, pmu::BOOTVEC, pmu::DMEMC, pmu::DMEMD].contains(&reg)));
    assert_eq!(io.regs[&pmu::REG_10A050], place.instance());
}

#[test]
fn foreign_stale_and_partial_bind_never_produce_a_receipt() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for (reg, value) in [
        (pmu::CPUCTL, 0x40),
        (pmu::INSTANCE, 1),
        (PMU_IRQ_STATUS, 8),
        (PMU_CTX_REQUEST, 0xbadf_1301),
    ] {
        let mut io = Device::new();
        io.regs.insert(reg, value);
        assert_eq!(
            bind(&mut io, place, ResetPolicy::Existing, |_| {}, None)
                .unwrap_err()
                .stage,
            Stage::Admission
        );
        assert!(io.writes.is_empty());
    }
    let mut io = Device::new();
    io.fail_write = Some(PMU_CTX_REQUEST);
    assert_eq!(
        bind(&mut io, place, ResetPolicy::Existing, |_| {}, None)
            .unwrap_err()
            .stage,
        Stage::Bind
    );
    assert_eq!(io.regs[&PMU_CTX_REQUEST], place.instance());
    assert!(!io.writes.iter().any(|&(reg, _)| reg == pmu::INSTANCE));
    let mut io = Device::new();
    io.no_ack = true;
    let mut waited = 0;
    let error = bind(
        &mut io,
        place,
        ResetPolicy::Existing,
        |us| waited += us,
        None,
    )
    .unwrap_err();
    assert_eq!((error.stage, error.status), (Stage::Bind, pmu::TIMEOUT));
    assert!(waited <= 10 * (POLLS as u32 + 2));
    assert_eq!(io.regs[&pmu::INSTANCE], place.instance());
    assert_eq!(
        bind(&mut io, place, ResetPolicy::Existing, |_| {}, None)
            .unwrap_err()
            .stage,
        Stage::Admission
    );
}

#[test]
fn halted_alias_requires_a_fresh_reset_before_flush_or_bind() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let mut io = Device::halted_alias();
    io.reset_release = Some((flcn::CPUCTL_HALTED, 1));
    io.regs.insert(pmu::ENGINE_RESET, 0x100);
    assert_eq!(inspect(&mut io, ResetPolicy::Existing), Ok(()));
    assert!(io.writes.is_empty());
    assert_eq!(
        bind(&mut io, place, ResetPolicy::Existing, |_| {}, None),
        Ok(place.instance())
    );
    assert_eq!(
        &io.writes[..2],
        &[(pmu::ENGINE_RESET, 0x101), (pmu::ENGINE_RESET, 0x100)]
    );
    assert_eq!(io.regs[&pmu::CPUCTL], flcn::CPUCTL_HALTED);
    assert!(!io.writes.iter().any(|&(reg, _)| [
        pmu::CPUCTL,
        pmu::CPUCTL_ALIAS,
        pmu::BOOTVEC,
        pmu::DMEMC,
        pmu::DMEMD
    ]
    .contains(&reg)));
}

#[test]
fn halted_alias_rejects_unproven_admission_without_writes() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for (reg, value) in [
        (pmu::CPUCTL, CPUCTL_HALTED_ALIAS | flcn::CPUCTL_STARTCPU),
        (pmu::CPUCTL, 0xffff_ffff),
        (pmu::REG_10A050, place.instance()),
        (PMU_CTX_REQUEST, place.instance()),
        (pmu::INSTANCE, place.instance()),
        (PMU_IRQ_STATUS, pmu::IRQ_CONTEXT_SWITCH),
        (PMU_IRQ_STATUS, 0x10),
        (pmu::IDLESTATE, 1),
        (pmu::DMACTL, 3),
        (pmu::DMACTL, 5),
        (pmu::DMACTL, 0xbadf_1301),
        (pmu::ENGINE_RESET_STATUS, 0),
        (pmu::ENGINE_RESET, 1),
    ] {
        let mut io = Device::halted_alias();
        io.regs.insert(reg, value);
        assert!(inspect(&mut io, ResetPolicy::Existing).is_err());
        assert_eq!(
            bind(&mut io, place, ResetPolicy::Existing, |_| {}, None)
                .unwrap_err()
                .stage,
            Stage::Admission
        );
        assert!(
            io.writes.is_empty(),
            "unexpected write for {reg:#x}={value:#x}"
        );
    }
}

#[test]
fn halted_alias_requires_reset_readbacks_scrub_completion_and_plain_halt() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for (release, ignored_reset_write, status) in [
        (None, Some(true), pmu::INVALID_STATE),
        (None, Some(false), pmu::INVALID_STATE),
        (Some((CPUCTL_HALTED_ALIAS, 1)), None, pmu::INVALID_STATE),
        (Some((CPUCTL_RESET_STATE, 1)), None, pmu::INVALID_STATE),
        (Some((flcn::CPUCTL_HALTED, 7)), None, pmu::TIMEOUT),
    ] {
        let mut io = Device::halted_alias();
        io.reset_release = release;
        io.ignored_reset_write = ignored_reset_write;
        let mut waited = 0;
        assert_eq!(
            bind(
                &mut io,
                place,
                ResetPolicy::Existing,
                |us| waited += us,
                None
            ),
            Err(Failure {
                stage: Stage::Reset,
                status,
                pre_ack: None
            })
        );
        assert!(waited <= 10 * (POLLS as u32 + 1));
        assert!(io.writes.iter().all(|&(reg, _)| reg == pmu::ENGINE_RESET));
    }
}

#[test]
fn residency_checkpoint_distinguishes_reset_epoch_without_changing_writes() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let setup = || {
        let mut io = Device::halted_alias();
        io.reset_release = Some((flcn::CPUCTL_HALTED, 1));
        io.regs.insert(pmu::BOOTVEC, 0x5e00);
        io.regs.insert(pmu::PMU_BASE + 0x240, 0xbadf_1301);
        io
    };
    let mut baseline = setup();
    assert_eq!(
        bind(&mut baseline, place, ResetPolicy::Existing, |_| {}, None),
        Ok(place.instance())
    );

    let mut io = setup();
    let mut samples = Vec::new();
    let mut observe = |point, sample| samples.push((point, sample));
    assert_eq!(
        bind(
            &mut io,
            place,
            ResetPolicy::Existing,
            |_| {},
            Some(&mut observe)
        ),
        Ok(place.instance())
    );
    assert_eq!(io.writes, baseline.writes);
    let summary: Vec<_> = samples
        .into_iter()
        .map(|(point, sample)| {
            assert_eq!(sample.valid, 0x3d);
            assert_eq!(sample.values[1], u32::MAX);
            // Even an unchanged, readable BOOTVEC does not turn a reset
            // witness into a claim of residency.
            assert_eq!(sample.values[2], 0x5e00);
            (point, sample.values[0], sample.values[5])
        })
        .collect();
    assert_eq!(
        summary,
        [
            (ResidencyPoint::Admitted, 0x50, 0),
            (ResidencyPoint::ResetVerified, 0x10, 0),
            (ResidencyPoint::Bound, 0x10, place.instance()),
        ]
    );
}

#[test]
fn residency_checkpoint_reports_no_local_reset_and_no_false_reset_success() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let mut io = Device::new();
    io.regs.insert(pmu::CPUCTL, flcn::CPUCTL_HALTED);
    let mut points = Vec::new();
    bind(
        &mut io,
        place,
        ResetPolicy::Existing,
        |_| {},
        Some(&mut |point, _| points.push(point)),
    )
    .unwrap();
    assert_eq!(
        points,
        [
            ResidencyPoint::Admitted,
            ResidencyPoint::NoLocalReset,
            ResidencyPoint::Bound
        ]
    );
    assert!(!io
        .writes
        .iter()
        .any(|&(offset, _)| offset == pmu::ENGINE_RESET));

    let mut io = Device::halted_alias();
    io.ignored_reset_write = Some(true);
    points.clear();
    let error = bind(
        &mut io,
        place,
        ResetPolicy::Existing,
        |_| {},
        Some(&mut |point, _| points.push(point)),
    )
    .unwrap_err();
    assert_eq!(error.stage, Stage::Reset);
    assert_eq!(points, [ResidencyPoint::Admitted]);
}

fn acr_stopped_device() -> Device {
    let mut io = Device::halted_alias();
    io.stock_request = Some(0x008e_d03d);
    io.regs.insert(PMU_SCTL, 0x7021);
    io.regs.insert(pmu::BOOTVEC, 0x5e00);
    io
}

#[test]
fn reset_free_gp104_binds_only_the_owned_instance_and_preserves_acr_state() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let mut io = acr_stopped_device();
    let mut samples = Vec::new();
    let mut observe = |point, sample| samples.push((point, sample));
    assert_eq!(
        bind(
            &mut io,
            place,
            ResetPolicy::PreserveAcrState,
            |_| {},
            Some(&mut observe)
        ),
        Ok(place.instance())
    );
    let (unchanged, bound) = samples.split_at(2);
    assert_eq!(unchanged[0].0, ResidencyPoint::Admitted);
    assert_eq!(unchanged[1].0, ResidencyPoint::NoLocalReset);
    assert_eq!(unchanged[0].1, unchanged[1].1);
    assert_eq!(unchanged[0].1.values, [0x50, 0x7021, 0x5e00, 1, 0, 0]);
    assert_eq!(
        bound,
        [(
            ResidencyPoint::Bound,
            ResidencySample {
                valid: 0x3f,
                values: [0x50, 0x7021, 0x5e00, 1, 0, place.instance()],
            }
        )]
    );
    let written_pmu_regs: Vec<_> = io
        .writes
        .iter()
        .filter(|&&(reg, _)| (pmu::PMU_BASE..pmu::PMU_BASE + 0x1000).contains(&reg))
        .map(|&(reg, _)| reg)
        .collect();
    assert_eq!(
        written_pmu_regs,
        [
            pmu::ITFEN,
            pmu::DEBUG1,
            pmu::INSTANCE,
            pmu::CTXACK,
            pmu::IRQSCLR
        ]
    );
}

#[test]
fn reset_free_gp104_refuses_mismatched_entry_without_writes_or_fallback() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for (reg, bad) in [
        (pmu::CPUCTL, 0x10),
        (PMU_SCTL, 0x3000),
        (pmu::BOOTVEC, 0),
        (pmu::BOOTVEC, 0xbadf_1301),
        (pmu::DMACTL, 3),
        (pmu::IDLESTATE, 1),
        (pmu::IDLESTATE, 0x81),
        (pmu::ENGINE_RESET, 1),
        (PMU_IRQ_STATUS, 0x40),
        (pmu::INSTANCE, place.instance()),
    ] {
        let mut io = acr_stopped_device();
        io.regs.insert(reg, bad);
        assert!(inspect(&mut io, ResetPolicy::PreserveAcrState).is_err());
        assert_eq!(
            bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None)
                .unwrap_err()
                .stage,
            Stage::Admission
        );
        assert!(io.writes.is_empty());
    }
}

#[test]
fn reset_free_gp104_blocks_progress_when_acr_state_changes_mid_bind() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for (trigger, expected) in [
        (0x70000, Stage::Flush),
        (pmu::ITFEN, Stage::StockAfterItfen),
        (pmu::DEBUG1, Stage::StockAfterDebug),
        (pmu::INSTANCE, Stage::StockAfterInstance),
        (pmu::CTXACK, Stage::StockBeforeIrqClear),
        (pmu::IRQSCLR, Stage::Readback),
    ] {
        let mut io = acr_stopped_device();
        io.change_on_write = Some((trigger, PMU_SCTL, 0x3000));
        let mut points = Vec::new();
        let error = bind(
            &mut io,
            place,
            ResetPolicy::PreserveAcrState,
            |_| {},
            Some(&mut |point, _| points.push(point)),
        )
        .unwrap_err();
        assert_eq!(error.stage, expected);
        assert_eq!(
            points,
            [ResidencyPoint::Admitted, ResidencyPoint::NoLocalReset]
        );
        assert!(!io.writes.iter().any(|&(reg, _)| reg == pmu::ENGINE_RESET));
        if !matches!(expected, Stage::StockBeforeIrqClear | Stage::Readback) {
            assert!(!io.writes.iter().any(|&(reg, _)| reg == pmu::CTXACK));
        }
    }
}

#[test]
fn reset_free_gp104_rejects_non_stock_or_foreign_request_before_ack() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for state in [0x008e_003f, 0x008e_a03d, 0xbadf_1301, u32::MAX] {
        let mut io = acr_stopped_device();
        io.stock_request = Some(state);
        let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
        assert_eq!(error.stage, Stage::StockWaitRequest);
        assert!(io
            .writes
            .iter()
            .all(|&(reg, _)| ![pmu::CTXACK, pmu::IRQSCLR, PMU_CTX_REQUEST].contains(&reg)));
    }

    for (reg, bad) in [
        (PMU_CTX_REQUEST, place.instance() + 1),
        (pmu::REG_10A050, place.instance() + 1),
        (PMU_IRQ_STATUS, 0x40),
    ] {
        let mut io = acr_stopped_device();
        io.change_on_write = Some((pmu::INSTANCE, reg, bad));
        let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
        assert_eq!(error.stage, Stage::StockAfterInstance);
        assert!(!io.writes.iter().any(|&(reg, _)| reg == pmu::CTXACK));
    }
}

#[test]
fn reset_free_gp104_bounds_waits_and_acknowledges_at_most_once() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for (no_request, expected, acks) in [
        (true, Stage::StockWaitRequest, 0),
        (false, Stage::StockWaitComplete, 1),
    ] {
        let mut io = acr_stopped_device();
        io.no_ack = no_request;
        io.stock_complete = false;
        let mut delays = 0;
        let error = bind(
            &mut io,
            place,
            ResetPolicy::PreserveAcrState,
            |usec| delays += usize::from(usec == 10),
            None,
        )
        .unwrap_err();
        assert_eq!((error.stage, error.status), (expected, pmu::TIMEOUT));
        // Request readiness and completion now have separate budgets. A request that is never
        // accepted exhausts the readiness budget exactly; an accepted one spends that budget
        // and then enters its own completion wait, which stops early when the PMU reports a
        // phase this bind refuses.
        if acks == 0 {
            assert_eq!(delays, POLLS);
        } else {
            assert!(delays > POLLS);
            assert!(delays <= POLLS + COMPLETION_POLLS);
        }
        assert_eq!(
            io.writes
                .iter()
                .filter(|&&(reg, _)| reg == pmu::CTXACK)
                .count(),
            acks
        );
        assert!(!io.writes.iter().any(|&(reg, _)| reg == pmu::IRQSCLR));
    }
}

#[test]
fn reset_free_gp104_accepts_the_observed_pending_bit_only_for_ack() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let mut io = acr_stopped_device();
    io.stock_pending_instance = true;
    assert_eq!(
        bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None),
        Ok(place.instance())
    );
    assert_eq!(io.regs[&pmu::INSTANCE], place.instance());
    assert_eq!(io.regs[&pmu::REG_10A050], place.instance());
    assert_eq!(io.regs[&pmu::BIND_STATE], 0x008e_003f);
    let bind_writes: Vec<_> = io
        .writes
        .iter()
        .copied()
        .filter(|&(offset, _)| {
            (pmu::INSTANCE == offset)
                || offset == pmu::CTXACK
                || offset == pmu::IRQSCLR
                || offset == PMU_CTX_REQUEST
        })
        .collect();
    assert_eq!(
        bind_writes,
        [
            (pmu::INSTANCE, place.instance()),
            (pmu::CTXACK, 2),
            (pmu::IRQSCLR, pmu::IRQ_CONTEXT_SWITCH),
        ]
    );
}

#[test]
fn reset_free_gp104_rejects_pending_without_the_fresh_owned_request() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let word = place.instance();
    for (reg, bad) in [
        (pmu::INSTANCE, (word + 1) | INSTANCE_PENDING),
        (pmu::INSTANCE, word ^ 0xc000_0000),
        (PMU_CTX_REQUEST, 0),
        (PMU_CTX_REQUEST, word + 1),
        (pmu::REG_10A050, word),
        (PMU_IRQ_STATUS, 0),
        (PMU_IRQ_STATUS, 0x48),
        (pmu::BIND_DONE, 1),
        (pmu::BIND_STATE, 0x008e_003f),
        (pmu::BIND_STATE, STOCK_PENDING_STATE ^ 4),
    ] {
        let mut io = acr_stopped_device();
        io.stock_pending_instance = true;
        io.change_on_write = Some((pmu::INSTANCE, reg, bad));
        let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
        let expected = match (reg, bad) {
            (PMU_CTX_REQUEST | PMU_IRQ_STATUS, 0) => (Stage::StockWaitRequest, pmu::TIMEOUT),
            (pmu::BIND_DONE | pmu::BIND_STATE, _) => (Stage::StockWaitRequest, pmu::INVALID_STATE),
            _ => (Stage::StockAfterInstance, pmu::INVALID_STATE),
        };
        assert_eq!((error.stage, error.status), expected, "{reg:#x} = {bad:#x}");
        assert!(!io
            .writes
            .iter()
            .any(|&(reg, _)| reg == pmu::CTXACK || reg == pmu::IRQSCLR));
    }

    let mut io = acr_stopped_device();
    io.stock_pending_instance = true;
    io.regs.insert(pmu::BIND_STATE, STOCK_PENDING_STATE);
    let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
    assert_eq!(error.stage, Stage::StockAfterDebug);
    assert!(!io
        .writes
        .iter()
        .any(|&(reg, _)| reg == pmu::INSTANCE || reg == pmu::CTXACK));
}

#[test]
fn reset_free_gp104_rejects_pending_or_unattached_completion_before_irq_clear() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let word = place.instance();
    for (reg, bad) in [
        (pmu::INSTANCE, word | INSTANCE_PENDING),
        (pmu::REG_10A050, 0),
        (pmu::REG_10A050, word + 1),
        (pmu::BIND_STATE, STOCK_PENDING_STATE | 2),
    ] {
        let mut io = acr_stopped_device();
        io.stock_pending_instance = true;
        io.change_on_write = Some((pmu::CTXACK, reg, bad));
        let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
        let stage = if reg == pmu::BIND_STATE {
            Stage::StockWaitComplete
        } else {
            Stage::StockBeforeIrqClear
        };
        assert_eq!(error.stage, stage);
        assert!(io.writes.contains(&(pmu::CTXACK, 2)));
        assert!(!io.writes.iter().any(|&(reg, _)| reg == pmu::IRQSCLR));
    }
}

struct StaggeredRequest {
    device: Device,
    polls: Option<usize>,
    busy_at_completion: bool,
}

impl RegisterIo for StaggeredRequest {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = self.device.read32(offset)?;
        if let (pmu::BIND_STATE, Some(poll)) = (offset, self.polls) {
            let regs = &mut self.device.regs;
            let instance = regs[&pmu::INSTANCE] & !INSTANCE_PENDING;
            match poll {
                0 => regs.insert(pmu::BIND_STATE, STOCK_PENDING_STATE),
                1 => regs.insert(PMU_CTX_REQUEST, instance),
                2 => regs.insert(PMU_IRQ_STATUS, pmu::IRQ_CONTEXT_SWITCH),
                // The first complete sample is followed by a partial recheck.
                3 => regs.insert(PMU_CTX_REQUEST, 0),
                4 => regs.insert(PMU_CTX_REQUEST, instance),
                _ => None,
            };
            self.polls = Some(poll + 1);
        }
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if offset == pmu::CTXACK {
            assert_eq!(self.polls, Some(7));
            assert_eq!(self.device.regs[&pmu::IDLESTATE], 1);
            self.polls = None;
        }
        self.device.write32(offset, value)?;
        if offset == pmu::INSTANCE {
            self.device.regs.insert(offset, value | INSTANCE_PENDING);
            self.device.regs.insert(pmu::IDLESTATE, 1);
            self.polls = Some(0);
        }
        if offset == pmu::CTXACK && !self.busy_at_completion {
            self.device.regs.insert(pmu::IDLESTATE, 0);
        }
        Ok(())
    }
}

#[test]
fn reset_free_gp104_waits_for_staggered_request_before_ack() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for busy_at_completion in [false, true] {
        let mut device = acr_stopped_device();
        device.no_ack = true; // The wrapper publishes each field independently.
        let mut io = StaggeredRequest {
            device,
            polls: None,
            busy_at_completion,
        };
        let result = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None);
        let writes = &io.device.writes;
        assert_eq!(
            writes
                .iter()
                .filter(|&&(reg, _)| reg == pmu::CTXACK)
                .count(),
            1
        );
        if busy_at_completion {
            assert_eq!(result.unwrap_err().stage, Stage::StockBeforeIrqClear);
            assert!(!writes.iter().any(|&(reg, _)| reg == pmu::IRQSCLR));
        } else {
            assert_eq!(result, Ok(place.instance()));
            assert!(writes.contains(&(pmu::IRQSCLR, pmu::IRQ_CONTEXT_SWITCH)));
        }
    }
}

struct SecondCheckFault {
    device: Device,
    fault: Option<(u32, Result<u32, NvStatus>)>,
    followup: Option<(u32, Result<u32, NvStatus>)>,
    persist: bool,
    clear_idle_on_ack: bool,
    instance_written: bool,
    armed: bool,
}

impl RegisterIo for SecondCheckFault {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.armed {
            if let Some((register, value)) = self.fault {
                if register == offset {
                    self.fault = self.followup.take();
                    if let (true, Ok(raw)) = (self.persist, value) {
                        self.device.regs.insert(register, raw);
                    }
                    return value;
                }
            }
        } else if self.instance_written && offset == pmu::BIND_STATE {
            self.armed = true;
        }
        self.device.read32(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.instance_written |= offset == pmu::INSTANCE;
        self.device.write32(offset, value)?;
        if offset == pmu::CTXACK && self.clear_idle_on_ack {
            self.device.regs.insert(pmu::IDLESTATE, 0);
        }
        Ok(())
    }
}

#[test]
fn reset_free_gp104_records_actual_second_check_failure_without_rereading() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let transport = NvStatus(0x55);
    for (field, value, cause, attempted, valid) in [
        (
            AckField::Control,
            Ok(0x10),
            PreAckCause::Predicate,
            0x001,
            0x001,
        ),
        (
            AckField::Idle,
            Ok(0xbadf_1301),
            PreAckCause::Unavailable,
            0x00f,
            0x007,
        ),
        (
            AckField::Idle,
            Ok(0x80),
            PreAckCause::Predicate,
            0x00f,
            0x00f,
        ),
        (
            AckField::Idle,
            Ok(0x83),
            PreAckCause::Predicate,
            0x00f,
            0x00f,
        ),
        (
            AckField::Request,
            Ok(place.instance() + 1),
            PreAckCause::Predicate,
            0x3ff,
            0x3ff,
        ),
        (
            AckField::Done,
            Err(transport),
            PreAckCause::Transport,
            0x7ff,
            0x3ff,
        ),
        (
            AckField::State,
            Ok(0x008e_003f),
            PreAckCause::Predicate,
            0xfff,
            0xfff,
        ),
    ] {
        let mut device = acr_stopped_device();
        device.stock_pending_instance = true;
        let register = ACK_REGS[field as usize];
        let mut io = SecondCheckFault {
            device,
            fault: Some((register, value)),
            followup: None,
            persist: false,
            clear_idle_on_ack: false,
            instance_written: false,
            armed: false,
        };
        let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
        assert_eq!(error.stage, Stage::StockBeforeAck);
        assert_eq!(error.status, value.err().unwrap_or(pmu::INVALID_STATE));
        let sample = error.pre_ack.unwrap();
        assert_eq!((sample.cause, sample.failed), (cause, field as u32 + 1));
        assert_eq!((sample.attempted, sample.valid), (attempted, valid));
        assert_eq!(sample.values[field as usize], value.unwrap_or(u32::MAX));
        assert_ne!(
            io.read32(register),
            value,
            "a later read cannot recover the failing value"
        );
        assert!(!io.device.writes.iter().any(|&(reg, _)| reg == pmu::CTXACK));
    }
}

#[test]
fn reset_free_gp104_returns_last_incomplete_second_check_on_request_timeout() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let mut device = acr_stopped_device();
    device.stock_pending_instance = true;
    let mut io = SecondCheckFault {
        device,
        fault: Some((PMU_CTX_REQUEST, Ok(0))),
        followup: None,
        persist: true,
        clear_idle_on_ack: false,
        instance_written: false,
        armed: false,
    };
    let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
    assert_eq!(
        (error.stage, error.status),
        (Stage::StockWaitRequest, pmu::TIMEOUT)
    );
    let sample = error.pre_ack.unwrap();
    assert_eq!(
        (sample.cause, sample.failed, sample.missing),
        (PreAckCause::Incomplete, 0, 1)
    );
    assert_eq!((sample.attempted, sample.valid), (0xfff, 0xfff));
    assert_eq!(sample.values[AckField::Request as usize], 0);
    assert!(!io.device.writes.iter().any(|&(reg, _)| reg == pmu::CTXACK));
}

fn phase5_idle_pulse(followup: Option<(AckField, u32)>) -> SecondCheckFault {
    let mut device = acr_stopped_device();
    device.stock_pending_instance = true;
    device.change_on_write = Some((pmu::INSTANCE, pmu::IDLESTATE, 1));
    SecondCheckFault {
        device,
        fault: Some((pmu::IDLESTATE, Ok(0x81))),
        followup: followup.map(|(field, value)| (ACK_REGS[field as usize], Ok(value))),
        persist: false,
        clear_idle_on_ack: true,
        instance_written: false,
        armed: false,
    }
}

#[test]
fn reset_free_gp104_accepts_exact_phase5_idle_pulse_and_requires_idle_after_ack() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    let mut io = phase5_idle_pulse(None);
    assert_eq!(
        bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None),
        Ok(place.instance())
    );
    assert!(io.fault.is_none());
    assert_eq!(io.device.regs[&pmu::IDLESTATE], 0);
    assert_eq!(
        io.device
            .writes
            .iter()
            .filter(|&&(reg, _)| reg == pmu::CTXACK)
            .count(),
        1
    );
    assert!(io
        .device
        .writes
        .contains(&(pmu::IRQSCLR, pmu::IRQ_CONTEXT_SWITCH)));

    let mut io = phase5_idle_pulse(None);
    io.clear_idle_on_ack = false;
    io.device.change_on_write = Some((pmu::CTXACK, pmu::IDLESTATE, 0x81));
    let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
    assert_eq!(error.stage, Stage::StockBeforeIrqClear);
    assert!(!io.device.writes.iter().any(|&(reg, _)| reg == pmu::IRQSCLR));
}

#[test]
fn reset_free_gp104_phase5_idle_pulse_requires_owned_pending_context() {
    let place = Placement::from_reservation(RESERVATION).unwrap();
    for (field, value, failed, cause) in [
        (AckField::Request, 0, AckField::Idle, PreAckCause::Predicate),
        (
            AckField::Request,
            place.instance() + 1,
            AckField::Request,
            PreAckCause::Predicate,
        ),
        (AckField::Irq, 0, AckField::Idle, PreAckCause::Predicate),
        (AckField::Irq, 0x48, AckField::Irq, PreAckCause::Predicate),
        (
            AckField::Instance,
            place.instance(),
            AckField::Instance,
            PreAckCause::Predicate,
        ),
        (
            AckField::Instance,
            place.instance() + 1,
            AckField::Instance,
            PreAckCause::Predicate,
        ),
        (
            AckField::Attached,
            place.instance(),
            AckField::Attached,
            PreAckCause::Predicate,
        ),
        (AckField::Done, 1, AckField::Done, PreAckCause::Predicate),
        (
            AckField::State,
            0x008e_003f,
            AckField::State,
            PreAckCause::Predicate,
        ),
        (AckField::State, 0, AckField::Idle, PreAckCause::Predicate),
        (
            AckField::State,
            0xbadf_1301,
            AckField::State,
            PreAckCause::Unavailable,
        ),
        (
            AckField::Instance,
            u32::MAX,
            AckField::Instance,
            PreAckCause::Unavailable,
        ),
    ] {
        let mut io = phase5_idle_pulse(Some((field, value)));
        let error = bind(&mut io, place, ResetPolicy::PreserveAcrState, |_| {}, None).unwrap_err();
        assert_eq!(error.stage, Stage::StockBeforeAck);
        let sample = error.pre_ack.unwrap();
        assert_eq!(sample.values[AckField::Idle as usize], 0x81);
        assert_eq!(sample.values[field as usize], value);
        assert_eq!((sample.cause, sample.failed), (cause, failed as u32 + 1));
        assert!(!io.device.writes.iter().any(|&(reg, _)| reg == pmu::CTXACK));
    }
}
