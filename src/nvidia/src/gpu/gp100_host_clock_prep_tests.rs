extern crate std;

use super::*;

fn baseline() -> HostClockSnapshot {
    HostClockSnapshot {
        reg_1370a0: 0x0003_0005,
        reg_1371c8: 2,
        reg_1371cc: 0,
        reg_137c00: 0,
        reg_137c04: 3,
        reg_137c10: 0x0003_0031,
        reg_137450: 0x8000_032a,
        reg_8d324: 0x11,
        reg_8d328: 0xdead_beef,
        reg_8e008: 0,
        reg_8d100: 0x1234_5678,
        pci_88: 0x1234_5679,
        pci_154: 0xdead_0070,
        pci_658: 0x1234_5678,
        pci_88_fn1: None,
        bif_9e0: GP100_BIF_9E0,
        bif_latency_us: GP100_BIF_LATENCY_US,
        bif_96b: GP100_BIF_96B,
        bif_96c: GP100_BIF_96C,
        bif_984: GP100_BIF_984,
        observe_1371d0: 0x8710_0002,
        observe_1371d4: 0x8710_0000,
        observe_1371d8: 0x8710_0000,
        observe_137270: 0x8710_0006,
        observe_1370b4: 0x01ff_8000,
        observe_1373bc: 0x1380,
    }
}

fn write_reg(reg: u32, mask: u32, value: u32) -> Write {
    Write { reg, mask, value }
}

fn apply(snapshot: &mut HostClockSnapshot, write: &Write) {
    match write.reg {
        REG_1371C8 => snapshot.reg_1371c8 = write.value,
        REG_1371CC => snapshot.reg_1371cc = write.value,
        REG_137C00 => snapshot.reg_137c00 = write.value,
        REG_137C10 => snapshot.reg_137c10 = write.value,
        REG_137C04 => snapshot.reg_137c04 = write.value,
        REG_8D328 => snapshot.reg_8d328 = write.value,
        REG_PCI_154 => snapshot.pci_154 = write.value,
        REG_137450 => snapshot.reg_137450 = write.value,
        REG_8E008 => snapshot.reg_8e008 = write.value,
        REG_PCI_658 => snapshot.pci_658 = write.value,
        REG_8D324 => snapshot.reg_8d324 = write.value,
        REG_PCI_88 => snapshot.pci_88 = write.value,
        REG_PCI_88_FN1 => snapshot.pci_88_fn1 = Some(write.value),
        REG_8D100 => snapshot.reg_8d100 = write.value,
        _ => panic!("unexpected write register {:#x}", write.reg),
    }
}

#[test]
fn nafll_request_decodes_observed_words() {
    let idle = [
        (NAFLL_STOCK_IDLE_WORDS[0], 32u16),
        (NAFLL_STOCK_IDLE_WORDS[1], 61),
        (NAFLL_STOCK_IDLE_WORDS[2], 61),
        (NAFLL_STOCK_IDLE_WORDS[3], 66),
    ];
    for (word, ndiv) in idle {
        let request = NafllRequest::decode(word).unwrap();
        assert_eq!(request.ndiv, ndiv);
        assert_eq!(request.mode, NAFLL_MODE_STOCK_IDLE);
        assert_eq!(request.upper, NAFLL_UPPER_STOCK);
        assert_eq!(request.low2, 0);
        assert_eq!(request.encode(), Ok(word));
    }

    let boot = [
        (NAFLL_NVDRIVER_S1_WORDS[0], 32u16),
        (NAFLL_NVDRIVER_S1_WORDS[1], 60),
        (NAFLL_NVDRIVER_S1_WORDS[2], 60),
        (NAFLL_NVDRIVER_S1_WORDS[3], 65),
    ];
    for (word, ndiv) in boot {
        let request = NafllRequest::decode(word).unwrap();
        assert_eq!(request.ndiv, ndiv);
        assert_eq!(request.mode, NAFLL_MODE_BOOT);
        assert_eq!(request.upper, NAFLL_UPPER_BOOT);
        assert_eq!(request.low2, 0);
        assert_eq!(request.encode(), Ok(word));
    }

    let holder = [
        (NAFLL_STOCK_HOLDER_WORDS[0], 95u16),
        (NAFLL_STOCK_HOLDER_WORDS[1], 95),
        (NAFLL_STOCK_HOLDER_WORDS[2], 93),
        (NAFLL_STOCK_HOLDER_WORDS[3], 86),
    ];
    for (word, ndiv) in holder {
        let request = NafllRequest::decode(word).unwrap();
        assert_eq!(request.ndiv, ndiv);
        assert_eq!(request.mode, NAFLL_MODE_STOCK_IDLE);
        assert_eq!(request.upper, NAFLL_UPPER_STOCK);
        assert_eq!(request.encode(), Ok(word));
    }
}

#[test]
fn nafll_request_refuses_unknown_fields() {
    assert_eq!(
        NafllRequest::decode(0x00f0_0200).unwrap_err(),
        NafllRefusal::Mode(0)
    );
    assert_eq!(
        NafllRequest::decode(0x00f0_0208).unwrap_err(),
        NafllRefusal::Mode(2)
    );
    assert_eq!(
        NafllRequest::decode(0x0010_0204).unwrap_err(),
        NafllRefusal::Upper(0x10)
    );
    assert_eq!(
        NafllRequest::decode(0x0030_0204).unwrap_err(),
        NafllRefusal::Upper(0x30)
    );
    for low2 in 1..=3u32 {
        assert_eq!(
            NafllRequest::decode(0x00f0_0204 | low2).unwrap_err(),
            NafllRefusal::Low2(low2 as u8)
        );
    }
    assert_eq!(
        NafllRequest::decode(0x00f0_0004).unwrap_err(),
        NafllRefusal::Ndiv(0)
    );
    assert_eq!(
        NafllRequest::decode(0x00f0_12d4).unwrap_err(),
        NafllRefusal::Ndiv(301)
    );
    let bad = NafllRequest {
        ndiv: 32,
        mode: 2,
        upper: 0x20,
        low2: 0,
    };
    assert_eq!(bad.encode(), Err(NafllRefusal::Mode(2)));
    assert_eq!(
        NafllRequest {
            ndiv: 0,
            mode: 1,
            upper: 0x20,
            low2: 0,
        }
        .encode(),
        Err(NafllRefusal::Ndiv(0))
    );
    assert_eq!(
        NafllRequest {
            ndiv: 32,
            mode: 1,
            upper: 0x10,
            low2: 0,
        }
        .encode(),
        Err(NafllRefusal::Upper(0x10))
    );
    assert_eq!(
        NafllRequest {
            ndiv: 32,
            mode: 1,
            upper: 0x20,
            low2: 1,
        }
        .encode(),
        Err(NafllRefusal::Low2(1))
    );
}

#[test]
fn clear_and_clock_rmw_vectors() {
    assert_eq!(update_1371c8(2), Some(0));
    assert_eq!(update_1371c8(0), None);
    assert_eq!(update_1371c8(0x1003_0003), Some(0));
    assert_eq!(update_1371cc(0), None);
    assert_eq!(update_1371cc(0x1003_0003), Some(0));

    assert_eq!(update_137c10(0x0003_1031), None);
    assert_eq!(update_137c10(0x0003_0031), Some(0x0003_1031));
    assert_eq!(update_137c10(0), Some(0x1001));

    assert_eq!(update_137c04(3), Some(0));
    assert_eq!(update_137c04(0), None);
    assert_eq!(update_137c04(2), Some(0));

    assert_eq!(update_137c00(0), Some(0xc4));
    assert_eq!(update_137c00(0xc4), None);
    assert_eq!(update_137c00(0x300), Some(0xc4));
}

#[test]
fn bif_and_pci_rmw_vectors() {
    assert_eq!(update_137450(0x8000_032a, 0x32a), Some(0x32a));
    assert_eq!(update_137450(0x0000_032a, 0x32a), None);
    assert_eq!(update_137450(0x7ff0_032a, 0x32a), None);
    assert_eq!(update_137450(0x8000_0000, 0x12_3456), Some(0x0002_3456));

    assert_eq!(update_8d328(0xdead_beef), Some(0x0101_beef));
    assert_eq!(update_8d328(0x0101_beef), None);

    assert_eq!(update_8e008(0), Some(8));
    assert_eq!(update_8e008(8), None);
    assert_eq!(update_8e008(0x1234_5678), Some(0x1234_5668));

    assert_eq!(update_8d324(0x11, 1), Some(0xfa1e));
    assert_eq!(update_8d324(0, 1000), Some(0x03d0_900e));
    assert_eq!(
        update_8d324(0, 0x2_0000),
        Some(0x2_0000u32.wrapping_mul(64_000) | 0xe)
    );
    assert_eq!(
        update_8d324(0, 0x2_0000),
        Some(0xf400_000e),
        "32-bit wrapping multiply"
    );

    assert_eq!(update_8d100(0x1234_5678, 0), Some(0x1234_ffff));
    assert_eq!(update_8d100(0x1234_5678, 1), Some(0x1234_00ff));
    assert_eq!(update_8d100(0x1234_ffff, 0), None);
    assert_eq!(update_8d100(0x1234_00ff, 1), None);

    assert_eq!(update_pci_154(0xdead_0070, 1), Some(0xdead_0020));
    assert_eq!(update_pci_154(0xdead_0070, 0), None);
    assert_eq!(update_pci_154(0xdead_0020, 1), None);

    assert_eq!(update_pci_88(0x1234_5679), Some(0x1234_5779));
    assert_eq!(update_pci_88(0x1234_5779), None);

    assert_eq!(update_pci_658(0x1234_5678), Some(0x1234_5f4c));
    assert_eq!(update_pci_658(0x1234_5f4c), None);
}

#[test]
fn plan_emits_ordered_minimal_writes_for_the_boot_snapshot() {
    let snapshot = baseline();
    let plan = HostClockPrepPlan::from_snapshot(&snapshot).unwrap();
    let expected = [
        write_reg(REG_1371C8, MASK_1371C8, 0),
        write_reg(REG_137C00, MASK_137C00, 0xc4),
        write_reg(REG_137C10, MASK_137C10, 0x0003_1031),
        write_reg(REG_137C04, MASK_137C04, 0),
        write_reg(REG_8D328, 0xffff_0000, 0x0101_beef),
        write_reg(REG_PCI_154, MASK_PCI_154, 0xdead_0020),
        write_reg(REG_137450, MASK_137450, 0x32a),
        write_reg(REG_8E008, MASK_8E008, 8),
        write_reg(REG_PCI_658, 0x0000_0f35, 0x1234_5f4c),
        write_reg(REG_8D324, MASK_8D324, 0x03d0_901e),
        write_reg(REG_PCI_88, MASK_PCI_88, 0x1234_5779),
        write_reg(REG_8D100, MASK_8D100, 0x1234_ffff),
    ];
    assert_eq!(plan.writes(), &expected);
    assert_eq!(plan.count(), expected.len());

    let mut post = snapshot;
    for write in plan.writes() {
        assert!(write_permitted(write.reg));
        assert!(!observe_only(write.reg));
        apply(&mut post, write);
    }
    assert_eq!(plan.verify_readback(&post), Ok(()));
    let mut bad = post;
    bad.reg_137c00 ^= 1;
    assert_eq!(plan.verify_readback(&bad), Err(1));
}

#[test]
fn plan_omits_writes_when_the_register_already_matches() {
    let mut snapshot = baseline();
    snapshot.reg_1371cc = 0;
    snapshot.reg_137c10 = 0x0003_1031;
    snapshot.reg_137450 = 0x0000_032a;
    snapshot.bif_96c = 0;
    let plan = HostClockPrepPlan::from_snapshot(&snapshot).unwrap();
    for write in plan.writes() {
        assert_ne!(write.reg, REG_1371CC);
        assert_ne!(write.reg, REG_137C10);
        assert_ne!(write.reg, REG_137450);
        assert_ne!(write.reg, REG_PCI_154);
    }
    assert_eq!(plan.writes()[0].reg, REG_1371C8);
}

#[test]
fn plan_handles_both_bif_96b_and_96c_modes() {
    let mut snapshot = baseline();
    snapshot.bif_96b = 1;
    let plan = HostClockPrepPlan::from_snapshot(&snapshot).unwrap();
    let last = plan.writes().last().unwrap();
    assert_eq!(*last, write_reg(REG_8D100, MASK_8D100, 0x1234_00ff));

    let mut snapshot = baseline();
    snapshot.bif_96c = 0;
    let plan = HostClockPrepPlan::from_snapshot(&snapshot).unwrap();
    assert!(!plan.writes().iter().any(|write| write.reg == REG_PCI_154));

    let mut snapshot = baseline();
    snapshot.bif_96c = 1;
    let plan = HostClockPrepPlan::from_snapshot(&snapshot).unwrap();
    assert!(plan.writes().iter().any(|write| write.reg == REG_PCI_154));
}

#[test]
fn plan_writes_second_pci_88_only_for_multi_function_bif() {
    let mut snapshot = baseline();
    snapshot.bif_984 = 2;
    assert_eq!(
        HostClockPrepPlan::from_snapshot(&snapshot)
            .unwrap_err()
            .field(),
        Some(HostClockField::Pci88Fn1)
    );
    snapshot.pci_88_fn1 = Some(0xabc0_0000);
    let plan = HostClockPrepPlan::from_snapshot(&snapshot).unwrap();
    assert_eq!(
        plan.writes().last().unwrap().reg,
        REG_8D100,
        "8d100 stays last"
    );
    let fn1 = plan
        .writes()
        .iter()
        .find(|write| write.reg == REG_PCI_88_FN1)
        .unwrap();
    assert_eq!(*fn1, write_reg(REG_PCI_88_FN1, MASK_PCI_88, 0xabc0_0100));
}

#[test]
fn plan_refuses_every_unexpected_prestate_without_a_plan() {
    let cases: [(fn(&mut HostClockSnapshot), HostClockField, u32); 20] = [
        (
            |s| s.reg_1370a0 = 0x0003_0004,
            HostClockField::Reg1370a0,
            0x0003_0004,
        ),
        (
            |s| s.reg_1370a0 = 0x0003_0007,
            HostClockField::Reg1370a0,
            0x0003_0007,
        ),
        (|s| s.reg_1370a0 = 0, HostClockField::Reg1370a0, 0),
        (
            |s| s.reg_1371c8 = 0x0000_0004,
            HostClockField::Reg1371c8,
            0x4,
        ),
        (|s| s.reg_1371cc = 0x0000_0004, HostClockField::Reg1371cc, 4),
        (|s| s.reg_137c00 = 0x1000, HostClockField::Reg137c00, 0x1000),
        (|s| s.reg_137c04 = 4, HostClockField::Reg137c04, 4),
        (
            |s| s.reg_137c10 = 0xdead_beef,
            HostClockField::Reg137c10,
            0xdead_beef,
        ),
        (
            |s| s.reg_137450 = 0x1234_5678,
            HostClockField::Reg137450,
            0x1234_5678,
        ),
        (
            |s| s.reg_8d324 = u32::MAX,
            HostClockField::Reg8d324,
            u32::MAX,
        ),
        (
            |s| s.reg_8d328 = 0xbad0_0001,
            HostClockField::Reg8d328,
            0xbad0_0001,
        ),
        (
            |s| s.reg_8e008 = u32::MAX,
            HostClockField::Reg8e008,
            u32::MAX,
        ),
        (
            |s| s.reg_8d100 = 0xbadf_0000,
            HostClockField::Reg8d100,
            0xbadf_0000,
        ),
        (|s| s.pci_88 = u32::MAX, HostClockField::Pci88, u32::MAX),
        (|s| s.pci_154 = u32::MAX, HostClockField::Pci154, u32::MAX),
        (|s| s.pci_658 = u32::MAX, HostClockField::Pci658, u32::MAX),
        (|s| s.bif_9e0 = 0x32b, HostClockField::Bif9e0, 0x32b),
        (|s| s.bif_latency_us = 0, HostClockField::BifLatencyUs, 0),
        (|s| s.bif_96b = 2, HostClockField::Bif96b, 2),
        (|s| s.bif_96c = 2, HostClockField::Bif96c, 2),
    ];
    for (mutate, field, value) in cases {
        let mut snapshot = baseline();
        let mut plan = HostClockPrepPlan::from_snapshot(&snapshot).unwrap();
        assert!(!plan.writes().is_empty());
        mutate(&mut snapshot);
        let refusal = plan.build_into(&snapshot).unwrap_err();
        assert!(plan.writes().is_empty(), "{field:?}");
        assert_eq!(
            refusal,
            HostClockRefusal::Unexpected { field, value },
            "{field:?}"
        );
        assert_eq!(refusal.field(), Some(field));
    }
}

#[test]
fn plan_refuses_unexpected_bif_984_and_observe_only_values() {
    let mut snapshot = baseline();
    snapshot.bif_984 = 0;
    assert_eq!(
        HostClockPrepPlan::from_snapshot(&snapshot).unwrap_err(),
        HostClockRefusal::Unexpected {
            field: HostClockField::Bif984,
            value: 0
        }
    );

    for (mutate, field) in [
        (
            (|s: &mut HostClockSnapshot| s.observe_1371d0 = 0x8710_0202)
                as fn(&mut HostClockSnapshot),
            HostClockField::Observe1371d0,
        ),
        (
            |s| s.observe_1371d4 = 0x8710_0202,
            HostClockField::Observe1371d4,
        ),
        (
            |s| s.observe_1371d8 = 0x8710_0202,
            HostClockField::Observe1371d8,
        ),
        (
            |s| s.observe_137270 = 0x8710_0003,
            HostClockField::Observe137270,
        ),
        (|s| s.observe_1370b4 = 0x1234, HostClockField::Observe1370b4),
        (
            |s| s.observe_1373bc = 0x1_0000,
            HostClockField::Observe1373bc,
        ),
    ] {
        let mut snapshot = baseline();
        mutate(&mut snapshot);
        let refusal = HostClockPrepPlan::from_snapshot(&snapshot).unwrap_err();
        assert_eq!(refusal.field(), Some(field));
    }
}

#[test]
fn observe_only_decoders_and_write_permissions() {
    assert_eq!(decode_divider_word(0x8710_0002), Some(DividerWord::BootGpc));
    assert_eq!(
        decode_divider_word(0x8710_0000),
        Some(DividerWord::BootZero)
    );
    assert_eq!(decode_divider_word(0x8710_0202), Some(DividerWord::P0Div2));
    assert_eq!(decode_divider_word(0xdead_beef), None);
    assert_eq!(decode_137270(0x8710_0006), Some(ClockControl137270::Boot6));
    assert_eq!(
        decode_137270(0x8710_0003),
        Some(ClockControl137270::P0Three)
    );
    assert_eq!(decode_137270(0), None);
    assert_eq!(decode_1370b4(0x8000), Some(Observed1370b4::Stock8000));
    assert_eq!(
        decode_1370b4(0x01ff_8000),
        Some(Observed1370b4::Cold1ff8000)
    );
    assert_eq!(decode_1370b4(0), None);
    assert_eq!(decode_1373bc(0x1380), Some(Observed1373bc::Nv1380));
    assert_eq!(decode_1373bc(0x1358), Some(Observed1373bc::Stock1358));
    assert_eq!(decode_1373bc(0x136c), Some(Observed1373bc::Stock136c));
    assert_eq!(decode_1373bc(0x1308), Some(Observed1373bc::Stock1308));
    assert_eq!(decode_1373bc(0), None);

    for reg in [
        REG_1371D0, REG_1371D4, REG_1371D8, REG_137270, REG_1370B4, REG_1373BC,
    ] {
        assert!(observe_only(reg), "{reg:#x}");
        assert!(!write_permitted(reg), "{reg:#x}");
    }
    for reg in NAFLL_SW_FREQ_REQ {
        assert!(!write_permitted(reg), "{reg:#x}");
    }
    assert!(!write_permitted(REG_1370A0));
    for reg in [
        REG_1371C8,
        REG_1371CC,
        REG_137C00,
        REG_137C10,
        REG_137C04,
        REG_137450,
        REG_8D328,
        REG_8D324,
        REG_8E008,
        REG_8D100,
        REG_PCI_88,
        REG_PCI_154,
        REG_PCI_658,
        REG_PCI_88_FN1,
    ] {
        assert!(write_permitted(reg), "{reg:#x}");
    }
}

#[test]
fn plan_never_writes_nafll_or_unproven_registers() {
    let plan = HostClockPrepPlan::from_snapshot(&baseline()).unwrap();
    for write in plan.writes() {
        assert!(!NAFLL_SW_FREQ_REQ.contains(&write.reg));
        assert!(!observe_only(write.reg));
        assert_ne!(write.reg, REG_1370A0);
    }
}

#[test]
fn nv017780_policy_matches_both_flags_and_preconditions() {
    let base = Nv017780Inputs {
        flag: false,
        bif_94e: 0,
        gpu_22c0_present: true,
        old_137450: 0x8000_032a,
        old_pci_154: 0xdead_0070,
        bif_9e0: 0x32a,
        aux_250: 0x12345,
        bif_96c: 1,
        bif_9b0: 0x8000_0001,
        bif_9a8: 0x0000_0070,
    };
    let flag0 = nv017780_policy(&base);
    assert_eq!(flag0.reg_137450, Some(0x32a));
    assert_eq!(flag0.bif_9b0, Some(1));
    assert_eq!(flag0.pci_154, Some(0xdead_0040));
    assert_eq!(flag0.bif_9a8, Some(0x40));

    let mut no_96c = base;
    no_96c.bif_96c = 0;
    let flag0 = nv017780_policy(&no_96c);
    assert_eq!(flag0.reg_137450, Some(0x32a));
    assert_eq!(flag0.pci_154, None);
    assert_eq!(flag0.bif_9a8, None);

    let mut flag1 = base;
    flag1.flag = true;
    let writes = nv017780_policy(&flag1);
    assert_eq!(writes.reg_137450, Some(0x8001_2345));
    assert_eq!(writes.bif_9b0, Some(0x8000_0001));
    assert_eq!(writes.pci_154, None);
    assert_eq!(writes.bif_9a8, None);

    let mut suppressed = base;
    suppressed.bif_94e = 1;
    assert_eq!(nv017780_policy(&suppressed), Nv017780Writes::NONE);
    let mut no_aux = base;
    no_aux.gpu_22c0_present = false;
    assert_eq!(nv017780_policy(&no_aux), Nv017780Writes::NONE);
}

#[test]
fn refusal_details_carry_their_snapshot_field() {
    let mut snapshot = baseline();
    snapshot.observe_137270 = 0x8710_0003;
    let refusal = HostClockPrepPlan::from_snapshot(&snapshot).unwrap_err();
    assert_eq!(refusal.field_id(), HostClockField::Observe137270.id());
    assert_eq!(HostClockRefusal::TooManyWrites.field_id(), 0);
    assert_eq!(HostClockRefusal::MissingPci88Fn1.field_id(), 15);
}

#[test]
fn p0_ldiv_update_vectors_and_refusals() {
    assert_eq!(P0_LDIV_MASK, 0xffff_c0c0);
    assert_eq!(P0_LDIV_VALUE, 0x0000_0202);
    assert_eq!(P0_LDIV_TARGET, 0x8710_0202);
    assert_eq!(P0_LDIV_REGS, [REG_1371D0, REG_1371D4, REG_1371D8]);

    // The proven boot and target pre-states per slot ([A]/[O] vectors).
    assert_eq!(p0_ldiv_update(0x8710_0002, 0), Some(0x8710_0202));
    assert_eq!(p0_ldiv_update(0x8710_0000, 1), Some(P0_LDIV_TARGET));
    assert_eq!(p0_ldiv_update(0x8710_0000, 2), Some(P0_LDIV_TARGET));
    for slot in 0..=2 {
        assert_eq!(p0_ldiv_update(P0_LDIV_TARGET, slot), Some(P0_LDIV_TARGET));
    }

    // Refusals: cold sentinel, unproven divider values, prefix changes.
    for old in [
        0x0110_0000,
        0x8710_0001,
        0x8710_0200,
        0x8710_0606,
        0x8610_0002,
        0x8711_0202,
        0x9710_0202,
        0x0000_0000,
        0xffff_ffff,
    ] {
        for slot in 0..=2 {
            assert_eq!(p0_ldiv_update(old, slot), None, "{old:#x} slot {slot}");
        }
    }
    // The boot words are slot-specific and unknown slots are always refused.
    assert_eq!(p0_ldiv_update(0x8710_0002, 1), None);
    assert_eq!(p0_ldiv_update(0x8710_0002, 2), None);
    assert_eq!(p0_ldiv_update(0x8710_0000, 0), None);
    assert_eq!(p0_ldiv_update(0x8710_0000, 3), None);
    assert_eq!(p0_ldiv_update(P0_LDIV_TARGET, 3), None);

    // The first-open host prep still treats these registers as observe-only.
    for reg in P0_LDIV_REGS {
        assert!(observe_only(reg), "{reg:#x}");
        assert!(!write_permitted(reg), "{reg:#x}");
    }
}

#[test]
fn plan_and_snapshot_stay_small() {
    assert!(core::mem::size_of::<HostClockPrepPlan>() <= 256);
    assert!(core::mem::size_of::<HostClockSnapshot>() <= 128);
}
