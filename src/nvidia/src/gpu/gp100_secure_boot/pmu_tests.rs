// SPDX-License-Identifier: LicenseRef-MITNC-1.1
extern crate std;
use super::{
    super::{
        card::{with_images, Card, PMC},
        memory,
    },
    *,
};
use crate::gpu::{
    gp100_acr::tests::{bootloader, early_release},
    registers::RegisterIo,
    stage::GPU_IS_LOST,
};
use nv_rs_abi::NvStatus;
use std::{collections::VecDeque, vec, vec::Vec};

const PRI_FAULT: u32 = 0xbadf_1100;
const FALCON_RM_REG: u32 = PMU_BASE + FALCON_RM;
const IMEMC: u32 = PMU_BASE + 0x180;
const IMEMD: u32 = PMU_BASE + 0x184;
const IMEMT: u32 = PMU_BASE + 0x188;
const LOST: Error = Error::Register(GPU_IS_LOST);

/// Wraps [`Card`] with scripted per-register read overrides and optional write refusal hooks
/// for edge cases that `Card`'s single-slot `bad_reads`/`refused` fields cannot express.
struct TestHost {
    card: Card,
    reads: VecDeque<(u32, u32)>,
    refuse_regs: Vec<u32>,
    delays: Vec<u32>,
    on_read: Option<fn(&mut TestHost, u32)>,
    dmem_corrupt_at: Option<usize>,
    dmem_reads: usize,
    raw_cpuctl: bool,
}

impl TestHost {
    fn new() -> Self {
        Self {
            card: Card::new(),
            reads: VecDeque::new(),
            refuse_regs: Vec::new(),
            delays: Vec::new(),
            on_read: None,
            dmem_corrupt_at: None,
            dmem_reads: 0,
            raw_cpuctl: false,
        }
    }

    fn queue_reads(&mut self, reg: u32, values: &[u32]) {
        for &value in values {
            self.reads.push_back((reg, value));
        }
    }
}

impl RegisterIo for TestHost {
    fn read32(&mut self, register: u32) -> Result<u32, NvStatus> {
        if let Some(hook) = self.on_read {
            hook(self, register);
        }
        if let Some(pos) = self.reads.iter().position(|&(reg, _)| reg == register) {
            return Ok(self.reads.remove(pos).unwrap().1);
        }
        let value = self.card.read32(register)?;
        if register == DMEMD {
            let index = self.dmem_reads;
            self.dmem_reads += 1;
            if self.dmem_corrupt_at == Some(index) {
                return Ok(value ^ 1);
            }
        }
        Ok(value)
    }

    fn write32(&mut self, register: u32, value: u32) -> Result<(), NvStatus> {
        if self.refuse_regs.contains(&register) {
            return Err(GPU_IS_LOST);
        }
        if self.raw_cpuctl && register == CPUCTL {
            self.card.writes.push((register, value));
            return Ok(());
        }
        self.card.write32(register, value)
    }
}

impl Host for TestHost {
    fn delay_us(&mut self, microseconds: u32) {
        self.delays.push(microseconds);
        self.card.delay_us(microseconds);
    }
    fn monotonic_ns(&mut self) -> u64 {
        self.card.monotonic_ns()
    }
    fn tick(&mut self) {
        self.card.tick();
    }
    fn note(&mut self, code: u32, value: u32) {
        self.card.note(code, value);
    }
}

#[test]
fn reset_clears_itfen_cycles_pmc_scrubs_and_writes_chip_id() {
    let mut host = TestHost::new();
    host.card.set(ITFEN, 0x5f);
    host.card.set(MAILBOX0, 0x1234_5678);
    host.queue_reads(
        DMACTL,
        &[FALCON_DMACTL_SCRUBBING, FALCON_DMACTL_SCRUBBING, 0x2, 0x0],
    );

    assert_eq!(reset(&mut host), Ok(()));
    assert_eq!(host.delays, vec![10, 10, 10]);

    let off = PMC & !NV_PMC_ENABLE_PMU_BIT;
    let expected = [
        (ITFEN, 0x5c),
        (IRQMCLR, u32::MAX),
        (PMC_ENABLE, off),
        (PMC_ENABLE, PMC),
        (MAILBOX0, 0x1234_5678),
        (FALCON_RM_REG, 0x1300_00a1),
    ];
    let positions = expected.map(|write| host.card.position(write));
    assert!(positions.is_sorted(), "{positions:?}");
    assert_eq!(host.card.get(FALCON_RM_REG), 0x1300_00a1);
}

#[test]
fn reset_tolerates_unreadable_itfen_and_ignored_write_errors() {
    let mut host = TestHost::new();
    host.queue_reads(ITFEN, &[PRI_FAULT]);
    assert_eq!(reset(&mut host), Ok(()));
    assert!(!host.card.writes.iter().any(|&(reg, _)| reg == ITFEN));
    assert!(host.card.writes.contains(&(IRQMCLR, u32::MAX)));

    let mut host = TestHost::new();
    host.card.set(ITFEN, 0x3);
    host.refuse_regs = vec![ITFEN, IRQMCLR];
    assert_eq!(reset(&mut host), Ok(()));
    assert_eq!(host.card.get(FALCON_RM_REG), 0x1300_00a1);
}

#[test]
fn reset_rejects_stuck_pmc_enable_and_fault_reads() {
    // PMU bit stuck high after clearing prevents re-enable and chip-id write.
    let mut host = TestHost::new();
    host.card.pmu_stays_on = true;
    assert_eq!(reset(&mut host), Err(Error::Fault));
    assert_eq!(host.card.get(FALCON_RM_REG), 0);
    assert!(!host.card.writes.contains(&(PMC_ENABLE, PMC)));

    // Fault on first or second PMC_ENABLE read.
    for first_fault in [true, false] {
        let mut host = TestHost::new();
        if first_fault {
            host.queue_reads(PMC_ENABLE, &[PRI_FAULT]);
        } else {
            host.card.bad_after = Some((
                (PMC_ENABLE, PMC & !NV_PMC_ENABLE_PMU_BIT),
                (PMC_ENABLE, PRI_FAULT, 1),
            ));
        }
        assert_eq!(reset(&mut host), Err(Error::Fault));
        assert_eq!(host.card.get(FALCON_RM_REG), 0);
    }

    // Transient PRI fault on DMACTL settles cleanly.
    let mut host = TestHost::new();
    host.queue_reads(DMACTL, &[PRI_FAULT, 0x4, 0]);
    assert_eq!(reset(&mut host), Ok(()));
    assert_eq!(host.delays, vec![10, 10]);

    // Stuck scrubbing bit or persistent DMACTL fault times out after 1000 polls (10 ms).
    for bad in [0x4, PRI_FAULT] {
        let mut host = TestHost::new();
        host.card.bad_reads = Some((DMACTL, bad, usize::MAX));
        assert_eq!(reset(&mut host), Err(Error::Timeout));
        assert_eq!(host.delays.len(), 1000);
        assert_eq!(host.card.get(FALCON_RM_REG), 0);
    }

    // Unreadable BOOT0 and refused FALCON_RM write propagate their errors.
    let mut host = TestHost::new();
    host.queue_reads(BOOT0, &[PRI_FAULT]);
    assert_eq!(reset(&mut host), Err(Error::Fault));
    assert!(!host
        .card
        .writes
        .iter()
        .any(|&(reg, _)| reg == FALCON_RM_REG));

    let mut host = TestHost::new();
    host.refuse_regs = vec![FALCON_RM_REG];
    assert_eq!(reset(&mut host), Err(LOST));
}

#[test]
fn stop_firmware_distinguishes_live_card_fault_from_gone_card() {
    let mut host = TestHost::new();
    assert_eq!(stop_firmware(&mut host), Ok(()));

    // Live card: BOOT0 reads normally -> original Error::Fault is preserved.
    let mut host = TestHost::new();
    host.card.pmu_stays_on = true;
    assert_eq!(stop_firmware(&mut host), Err(Error::Fault));

    // Single transient BOOT0 fault: read_twice succeeds -> still not gone.
    let mut host = TestHost::new();
    host.card.pmu_stays_on = true;
    host.queue_reads(BOOT0, &[PRI_FAULT]);
    assert_eq!(stop_firmware(&mut host), Err(Error::Fault));

    // Card gone: both BOOT0 reads fail -> Error::Unreadable.
    let mut host = TestHost::new();
    host.card.pmu_stays_on = true;
    host.card.bad_reads = Some((BOOT0, PRI_FAULT, usize::MAX));
    assert_eq!(stop_firmware(&mut host), Err(Error::Unreadable));
}

#[test]
fn instance_word_sets_valid_bit_and_shifts_address() {
    assert_eq!(INSTANCE_VALID, 1 << 30);
    assert_eq!(TRANSFERS, [4, 0, 4, 5, 6]);
    assert_eq!(instance_word(0), INSTANCE_VALID);
    assert_eq!(instance_word(0x3_fe21_0000), INSTANCE_VALID | 0x3f_e210);
    assert_eq!(instance_word(0xff_ffff_f000), INSTANCE_VALID | 0x0fff_ffff);
}

#[test]
fn write_transfers_writes_all_five_slots_and_propagates_error() {
    let mut host = TestHost::new();
    assert_eq!(write_transfers(&mut host), Ok(()));
    let expected: Vec<(u32, u32)> = (0..5)
        .map(|i| (TRANSFER_INDEX + (i as u32) * 4, TRANSFERS[i]))
        .collect();
    assert_eq!(host.card.writes, expected);

    let mut host = TestHost::new();
    host.refuse_regs = vec![TRANSFER_INDEX + 8];
    assert_eq!(write_transfers(&mut host), Err(LOST));
    assert_eq!(host.card.writes, expected[..2]);
}

#[test]
fn bind_programs_registers_and_waits_for_both_context_states() {
    let mut host = TestHost::new();
    host.card.set(ITFEN, 0x10);
    host.card.set(DEBUG1, 0x0002);
    host.card.set(IRQSCLR, 0x40);
    host.card.set(CTXACK, 0x1);
    host.queue_reads(DEBUG_DATA, &[PRI_FAULT, 1 << 12, 5 << 12, 5 << 12, 0]);

    let inst = 0x3_fe21_0000;
    assert_eq!(bind(&mut host, inst), Ok(()));
    assert_eq!(host.delays, vec![10, 10, 10]);

    let order = [
        (ITFEN, 0x11),
        (TRANSFER_INDEX, TRANSFERS[0]),
        (TRANSFER_INDEX + 16, TRANSFERS[4]),
        (DEBUG1, 0x1_0002),
        (INSTANCE, instance_word(inst)),
        (DEBUG_INDEX, 0x30e),
        (IRQSCLR, 0x48),
        (CTXACK, 0x3),
    ];
    let positions = order.map(|write| host.card.position(write));
    assert!(positions.is_sorted(), "{positions:?}");
    let debug_idx_writes = host
        .card
        .writes
        .iter()
        .filter(|&&w| w == (DEBUG_INDEX, 0x30e))
        .count();
    assert_eq!(debug_idx_writes, 5);

    // Timeout waiting for state 5 skips IRQSCLR and CTXACK.
    let mut host = TestHost::new();
    host.card.bad_reads = Some((DEBUG_DATA, 1 << 12, usize::MAX));
    assert_eq!(bind(&mut host, inst), Err(Error::Timeout));
    assert!(!host.card.writes.iter().any(|&(reg, _)| reg == CTXACK));

    // Timeout waiting for state 0 after reaching state 5.
    let mut host = TestHost::new();
    host.card.bad_after = Some(((CTXACK, 2), (DEBUG_DATA, 5 << 12, usize::MAX)));
    assert_eq!(bind(&mut host, inst), Err(Error::Timeout));

    // Fault reads on ITFEN and CTXACK propagate immediately.
    let mut host = TestHost::new();
    host.queue_reads(ITFEN, &[PRI_FAULT]);
    assert_eq!(bind(&mut host, inst), Err(Error::Fault));

    let mut host = TestHost::new();
    host.queue_reads(CTXACK, &[PRI_FAULT]);
    assert_eq!(bind(&mut host, inst), Err(Error::Fault));
}

#[test]
fn load_bootloader_validates_imem_and_dmem_readback() {
    let (ucode, boot) = (early_release(), bootloader());
    let firmware = AcrFirmware::parse(&ucode, &boot).unwrap();

    // Exact-fit HWCFG (256 B) places the bootloader at IMEM offset 0.
    let mut host = TestHost::new();
    host.card.set(HWCFG, 1);
    assert_eq!(load_bootloader(&mut host, &firmware), Ok(()));
    assert_eq!(host.card.position((IMEMC, 0x0100_0000)), 0);
    assert!(host
        .card
        .writes
        .contains(&(IMEMT, firmware.boot_address >> 8)));
    assert!(host.card.writes.contains(&(IMEMD, 0x1234_5678)));
    assert!(host.card.writes.contains(&(DMEMC, PORT_WRITE)));
    assert!(host.card.writes.contains(&(DMEMC, PORT_READ)));
    assert_eq!(host.dmem_reads, BOOT_DESCRIPTOR_WORDS);

    // HWCFG too small or unreadable.
    let mut host = TestHost::new();
    host.card.set(HWCFG, 0);
    assert_eq!(load_bootloader(&mut host, &firmware), Err(Error::Firmware));
    assert!(host.card.writes.is_empty());

    let mut host = TestHost::new();
    host.queue_reads(HWCFG, &[PRI_FAULT]);
    assert_eq!(load_bootloader(&mut host, &firmware), Err(Error::Fault));

    // DMEM readback mismatch on descriptor word 9 (code_dma_base) returns Error::Fault.
    let mut host = TestHost::new();
    host.dmem_corrupt_at = Some(9);
    assert_eq!(load_bootloader(&mut host, &firmware), Err(Error::Fault));

    // Empty and non-256-multiple bootloaders are rejected before writing IMEM.
    let mut bad = AcrFirmware::parse(&ucode, &boot).unwrap();
    let full = bad.bootloader;
    for slice in [&[][..], &full[..252]] {
        bad.bootloader = slice;
        let mut host = TestHost::new();
        assert_eq!(load_bootloader(&mut host, &bad), Err(Error::Firmware));
        assert!(host.card.writes.is_empty());
    }

    // DMEM readback mismatch on trailing boot argument word (load image has 2 extra zeros).
    with_images(|_, images| {
        let mut host = TestHost::new();
        host.dmem_corrupt_at = Some(BOOT_DESCRIPTOR_WORDS + 1);
        assert_eq!(
            load_bootloader(&mut host, images.load.firmware),
            Err(Error::Fault)
        );
    });
}

#[test]
fn run_acr_handles_success_refusal_errors_fault_mailbox_and_timeout() {
    let setup = || {
        let mut host = TestHost::new();
        host.raw_cpuctl = true;
        host.card.set(CPUCTL, HALTED);
        host
    };

    // Success: sentinel, bootvec, start, transient CPUCTL fault ignored, mailbox 0, IRQSCLR.
    let mut host = setup();
    host.queue_reads(MAILBOX0, &[0]);
    host.queue_reads(CPUCTL, &[PRI_FAULT, 0, HALTED]);
    assert_eq!(run_acr(&mut host, 0x0fd00), Ok(()));
    assert_eq!(
        host.card.writes,
        [
            (MAILBOX0, 0xcafe_beef),
            (BOOTVEC, 0x0fd00),
            (CPUCTL, START),
            (IRQSCLR, HALTED),
        ]
    );
    assert_eq!(host.card.note_values(note::ACR_MAILBOX), [0]);

    // Mailbox 0 with failed IRQSCLR write returns the write error.
    let mut host = setup();
    host.queue_reads(MAILBOX0, &[0]);
    host.refuse_regs = vec![IRQSCLR];
    assert_eq!(run_acr(&mut host, 0x0fd00), Err(LOST));

    // SIGNATURE_REFUSED (0x10), generic ACR error (0x7), and PRI fault word in MAILBOX0.
    for (mailbox, expected, refuse_clr) in [
        (SIGNATURE_REFUSED, Err(Error::Refused), false),
        (0x7, Err(Error::Acr(0x7)), true),
        (PRI_FAULT, Err(Error::Acr(PRI_FAULT)), false),
    ] {
        let mut host = setup();
        host.queue_reads(MAILBOX0, &[mailbox]);
        if refuse_clr {
            host.refuse_regs = vec![IRQSCLR];
        }
        assert_eq!(run_acr(&mut host, 0x0fd00), expected);
        assert_eq!(host.card.note_values(note::ACR_MAILBOX), [mailbox]);
        if !refuse_clr {
            assert_eq!(host.card.writes.last(), Some(&(IRQSCLR, HALTED)));
        }
    }

    // Timeout when CPUCTL never halts or stays PRI fault.
    for cpuctl in [0, PRI_FAULT] {
        let mut host = TestHost::new();
        host.raw_cpuctl = true;
        host.card.set(CPUCTL, cpuctl);
        assert_eq!(run_acr(&mut host, 0x0fd00), Err(Error::Timeout));
        assert_eq!(host.card.note_values(note::ACR_MAILBOX), []);
        assert!(!host.card.writes.iter().any(|&(reg, _)| reg == IRQSCLR));
    }
}

#[test]
fn prove_always_resets_afterwards_and_preserves_first_error() {
    let count_resets = |card: &Card| {
        card.writes
            .iter()
            .filter(|&&w| w == (PMC_ENABLE, PMC & !NV_PMC_ENABLE_PMU_BIT))
            .count()
    };
    with_images(|layout, images| {
        // Success path runs reset -> bind -> load_bootloader -> reset and notes PMU_PROOF.
        let mut host = TestHost::new();
        assert_eq!(prove(&mut host, layout, &images.unload), Ok(()));
        assert_eq!(host.card.note_values(note::PMU_PROOF), [1]);
        assert!(!host.card.pmu_live);
        assert_eq!(count_resets(&host.card), 2);

        // Staged failure still triggers trailing reset and skips PMU_PROOF.
        let mut host = TestHost::new();
        host.card.set(HWCFG, 0);
        assert_eq!(
            prove(&mut host, layout, &images.unload),
            Err(Error::Firmware)
        );
        assert_eq!(host.card.note_values(note::PMU_PROOF), []);
        assert_eq!(count_resets(&host.card), 2);

        // First error wins even when the trailing reset also fails.
        let mut host = TestHost::new();
        host.card.set(HWCFG, 0);
        host.on_read = Some(|h, reg| {
            if reg == HWCFG {
                h.card.pmu_stays_on = true;
            }
        });
        assert_eq!(
            prove(&mut host, layout, &images.unload),
            Err(Error::Firmware)
        );
        assert_eq!(host.card.note_values(note::PMU_PROOF), []);

        // Trailing reset failure after successful staging returns reset's error without proof note.
        let mut host = TestHost::new();
        host.on_read = Some(|h, reg| {
            if reg == DMEMD {
                h.card.pmu_stays_on = true;
            }
        });
        assert_eq!(prove(&mut host, layout, &images.unload), Err(Error::Fault));
        assert_eq!(host.card.note_values(note::PMU_PROOF), []);
    });
}

#[test]
fn load_acr_records_stages_sets_acr_ran_and_checks_wpr_bounds() {
    with_images(|layout, images| {
        let mut card = Card::new();
        let mut session = Session::default();
        assert_eq!(memory::write(&mut card, layout, images), Ok(()));
        assert_eq!(
            load_acr(&mut card, &mut session, layout, &images.load),
            Ok(())
        );
        assert!(session.acr_ran);
        assert_eq!(card.note_values(note::LOAD_STAGE), [1, 2, 3, 4, 5]);
        let start = (layout.wpr() >> 16) as u32;
        let end = ((layout.wpr() + u64::from(REGION_BYTES)) >> 16) as u32;
        assert_eq!(card.note_values(note::WPR_REQUESTED), [start]);
        assert_eq!(card.note_values(note::WPR_REQUESTED + 1), [end]);
        assert_eq!(card.note_values(note::WPR_READ), [start]);
        assert_eq!(card.note_values(note::WPR_READ + 1), [end - 2]);
        assert_eq!(card.note_values(note::ACR_MAILBOX), [0]);

        // Signature refusal still leaves session.acr_ran set and stops at stage 3.
        let mut card = Card::new();
        let mut session = Session::default();
        assert_eq!(memory::write(&mut card, layout, images), Ok(()));
        card.load_mailbox = SIGNATURE_REFUSED;
        assert_eq!(
            load_acr(&mut card, &mut session, layout, &images.load),
            Err(Error::Refused)
        );
        assert!(session.acr_ran);
        assert_eq!(card.note_values(note::LOAD_STAGE), [1, 2, 3]);
        assert_eq!(card.note_values(note::WPR_READ), []);

        // Wrong WPR start or wrong limit fails after stage 4.
        for bad_limit in [false, true] {
            let mut card = Card::new();
            let mut session = Session::default();
            assert_eq!(memory::write(&mut card, layout, images), Ok(()));
            if bad_limit {
                card.limit_error = 0x200;
            } else {
                let wpr_info = super::super::WPR_INFO;
                card.bad_after = Some(((wpr_info, 2), (wpr_info, 0x3fe_1202, 1)));
            }
            assert_eq!(
                load_acr(&mut card, &mut session, layout, &images.load),
                Err(Error::Fault)
            );
            assert!(session.acr_ran);
            assert_eq!(card.note_values(note::LOAD_STAGE), [1, 2, 3, 4]);
        }
    });
}

#[test]
fn unload_acr_clears_pmu_runs_writes_code_and_runs_unload() {
    with_images(|layout, images| {
        let running = || Session {
            pmu_runs: true,
            ..Session::default()
        };
        // Success path: clears pmu_runs, writes unload code, resets twice, releases region.
        let mut card = Card::new();
        let mut session = running();
        assert_eq!(memory::write(&mut card, layout, images), Ok(()));
        assert_eq!(
            load_acr(&mut card, &mut session, layout, &images.load),
            Ok(())
        );
        assert!(card.protected());
        card.writes.clear();
        card.stores.clear();
        card.notes.clear();
        assert_eq!(
            unload_acr(&mut card, &mut session, layout, &images.unload),
            Ok(())
        );
        assert!(!session.pmu_runs);
        assert!(!card.protected());
        assert!(card.stores.contains(&layout.code()));
        assert!(card.holds(layout.code(), images.unload.bytes));
        assert_eq!(card.note_values(note::ACR_MAILBOX), [0]);
        let resets = card
            .writes
            .iter()
            .filter(|&&w| w == (PMC_ENABLE, PMC & !NV_PMC_ENABLE_PMU_BIT))
            .count();
        assert_eq!(resets, 2);

        // First reset failure leaves session.pmu_runs untouched and skips write_code.
        let mut card = Card::new();
        let mut session = running();
        card.pmu_stays_on = true;
        assert_eq!(
            unload_acr(&mut card, &mut session, layout, &images.unload),
            Err(Error::Fault)
        );
        assert!(session.pmu_runs);
        assert!(card.stores.is_empty());

        // Refused and generic ACR errors still clear pmu_runs.
        for (mailbox, expected) in [
            (SIGNATURE_REFUSED, Err(Error::Refused)),
            (0x42, Err(Error::Acr(0x42))),
        ] {
            let mut card = Card::new();
            let mut session = running();
            assert_eq!(memory::write(&mut card, layout, images), Ok(()));
            card.unload_mailboxes = vec![mailbox];
            assert_eq!(
                unload_acr(&mut card, &mut session, layout, &images.unload),
                expected
            );
            assert!(!session.pmu_runs);
        }
    });
}

#[test]
fn debug_mode_notes_bit_and_rejects_faulty_pmc_enable() {
    for (fuse, expected, note_val) in [(0x0010_0000, Ok(true), 1), (0x0000_0001, Ok(false), 0)] {
        let mut card = Card::new();
        card.set(FUSES, fuse);
        assert_eq!(debug_mode(&mut card), expected);
        assert_eq!(card.note_values(note::PMU_DEBUG), [note_val]);
    }
    let mut card = Card::new();
    card.set(PMC_ENABLE, PRI_FAULT);
    assert_eq!(debug_mode(&mut card), Err(Error::Fault));
    assert_eq!(card.note_values(note::PMU_DEBUG), []);
}
