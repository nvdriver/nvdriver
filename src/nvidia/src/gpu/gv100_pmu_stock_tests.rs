//! Vectors are the original driver's own requests as captured on the card
//! (posted form, before the PMU wrote its status), reduced to their non-zero
//! bytes.
use super::*;

extern crate std;
use std::vec::Vec;

fn nonzero(bytes: &[u8]) -> Vec<(usize, u8)> {
    bytes
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, b)| b != 0)
        .collect()
}

#[test]
fn group_and_function_requests_match_the_captured_ones() {
    let mut out = [0xa5u8; REQUEST_MAX];
    // PERF class 0x1c: INIT keeps the inline request (W8 showed the 0x14
    // form is rejected there); the runtime re-init uses the 0x14 header.
    assert_eq!(step_request(START[0], &mut out), Some(0x434));
    assert_eq!(nonzero(&out[..0x434]), [(1, 0x13), (4, 0x1b), (0x10, 0x1c)]);
    assert_eq!(step_request_runtime(START[0], &mut out), Some(0x14));
    assert_eq!(nonzero(&out[..0x14]), [(1, 0x13), (4, 0x1b), (0x10, 0x1c)]);
    // THERM function 3.
    assert_eq!(step_request(START[15], &mut out), Some(0x14));
    assert_eq!(
        nonzero(&out[..0x14]),
        [
            (1, 0x14),
            (2, 3),
            (4, 0x1b),
            (0x10, 0x6c),
            (0x11, 0x18),
            (0x12, 4)
        ]
    );
    // CLK load of the ADCs, then of the effective-average feature.
    assert_eq!(step_request(START[27], &mut out), Some(0x20));
    assert_eq!(
        nonzero(&out[..0x20]),
        [(1, 0x0d), (2, 0x0a), (4, 0x1b), (0x10, 2), (0x14, 0x18)]
    );
    // The V/F curve read: CLK class 5, copy-out.
    assert_eq!(step_request(START[33], &mut out), Some(0x124));
    assert_eq!(
        nonzero(&out[..0x124]),
        [(1, 0x0d), (4, 0x1b), (0x10, 5), (0x11, 1)]
    );
    // The limits read keeps its one input byte.
    assert_eq!(step_request(START[32], &mut out), Some(0x54));
    assert_eq!(
        nonzero(&out[..0x54]),
        [(1, 0x13), (2, 0x0e), (4, 0x1b), (0x50, 7)]
    );
    // The monitored equations: mask 7, then equation 0, 3 and 2 with type 2.
    assert_eq!(step_request(START[31], &mut out), Some(0x214));
    assert_eq!(
        nonzero(&out[..0x214]),
        [
            (1, 0x13),
            (2, 0x0d),
            (4, 0x1b),
            (0x10, 7),
            (0x17, 2),
            (0x34, 3),
            (0x37, 2),
            (0x54, 2),
            (0x57, 2)
        ]
    );
    assert_eq!(step_request(START[0], &mut out[..0x433]), None);
    assert_eq!(step_request_runtime(START[0], &mut out[..0x13]), None);
}

#[test]
fn start_sequence_has_every_group_once_in_order() {
    let groups: Vec<usize> = START
        .iter()
        .filter_map(|step| match step {
            Step::Group(index) => Some(*index),
            Step::Function(..) => None,
        })
        .collect();
    // During START every V/F group is posted once, in order. The unit-0x0c
    // client group is not a GROUPS entry; its raw blob is uploaded by
    // stock_vf_prepare and its SET comes from the interleaved block.
    assert_eq!(groups, (0..GROUPS.len()).collect::<Vec<_>>());
    // Heap sizes as captured: (request + 0x17) & !3.
    let heaps: Vec<u32> = GROUPS
        .iter()
        .map(|g| (u32::from(g.request) + 0x17) & !3)
        .collect();
    assert_eq!(
        heaps,
        [
            0x448, 0x138, 0x208, 0x138, 0x38, 0x58, 0x418, 0x178, 0x208, 0x68, 0x78, 0x48, 0x48,
            0x48, 0x178, 0xb8, 0x1b8, 0xd8, 0x68, 0x68, 0x138, 0x108
        ]
    );
    for pair in GROUPS.windows(2) {
        assert_ne!(pair[0].surface, pair[1].surface);
    }
}

#[test]
fn volt_rail_get_sits_between_the_load_and_therm_six() {
    // Captured stock posts 19/20/21: VOLT fn 3 (LOAD), VOLT fn 4 (rail GET),
    // THERM fn 6. The class-0x24 node waits on command 21 (the GET), so the
    // GET must be posted at this point, not after the INIT hook.
    let load = START
        .iter()
        .position(|step| matches!(step, Step::Function(UNIT_VOLT, 0x03, 0x10, _)))
        .expect("VOLT LOAD step");
    assert!(matches!(
        START[load + 1],
        Step::Function(UNIT_VOLT, 0x04, 0x18, _)
    ));
    assert!(matches!(
        START[load + 2],
        Step::Function(UNIT_THERM, 0x06, 0x1c, _)
    ));
    let mut out = [0xa5u8; REQUEST_MAX];
    assert_eq!(step_request(START[load + 1], &mut out), Some(0x18));
    assert_eq!(nonzero(&out[..0x18]), [(1, 0x0e), (2, 4), (4, 0x1b)]);
}

#[test]
fn client_groups_are_the_stock_surfaces() {
    assert_eq!(CLIENT_GROUPS.len(), 2);
    assert_eq!(CLIENT_GROUPS[0].surface, 0x43a60);
    assert_eq!(CLIENT_GROUPS[1].surface, 0x3ba60);
    for group in CLIENT_GROUPS.iter() {
        assert_eq!(group.bytes.len(), 0x410);
    }
    // The unit-0x0c boardobj block and the InfoROM block, byte-for-byte
    // from the stock trace.
    assert_eq!(&CLIENT_GROUPS[0].bytes[..4], &[0x35, 0x10, 0x02, 0x35]);
    assert_eq!(&CLIENT_GROUPS[1].bytes[..4], &[0x30, 0xf4, 0xbd, 0xe4]);
}

#[test]
fn change_requests_match_the_first_boost_of_the_original() {
    // The original's change to 1290 MHz at 31 C: 756,250 uV, floor 656,250 uV.
    let change = Change {
        voltage_uv: 756_250,
        floor_uv: 656_250,
        clocks_khz: [1_290_000, 1_230_000, 1_200_000, 1_162_000],
    };
    let mut out = [0xa5u8; RAIL_LIST_BYTES];
    assert_eq!(
        rail_request(&mut out, true, change.voltage_uv, change.floor_uv),
        Some(0xd8)
    );
    let mut rail = Vec::from([
        (1, 0x0e),
        (2, 0x02),
        (4, 0x1b),
        (0x10, 1),
        (0x14, 1),
        (0x1c, 0x1a),
        (0x1d, 0x8a),
        (0x1e, 0x0b),
        (0x20, 0x7a),
        (0x21, 0x03),
        (0x22, 0x0a),
    ]);
    rail.extend([0x30, 0x48, 0x60, 0x78, 0x90, 0xa8, 0xc0].map(|at| (at, 0xff)));
    assert_eq!(nonzero(&out), rail);
    assert_eq!(
        rail_request(&mut out, false, change.voltage_uv, change.floor_uv),
        Some(0xd8)
    );
    assert_eq!(out[2], 0x05);

    assert_eq!(inject_request(&mut out, &change), Some(0xd8));
    assert_eq!(
        nonzero(&out),
        [
            (1, 0x0d),
            (2, 0x0b),
            (4, 0x1b),
            (0x10, 4),
            (0x14, 1),
            (0x18, 0x10),
            (0x19, 0xaf),
            (0x1a, 0x13),
            (0x20, 2),
            (0x24, 0xb0),
            (0x25, 0xc4),
            (0x26, 0x12),
            (0x2c, 4),
            (0x30, 0x80),
            (0x31, 0x4f),
            (0x32, 0x12),
            (0x3a, 0x10),
            (0x3c, 0x10),
            (0x3d, 0xbb),
            (0x3e, 0x11),
            (0xa4, 1),
            (0xac, 0x1a),
            (0xad, 0x8a),
            (0xae, 0x0b),
            (0xb0, 0x7a),
            (0xb1, 0x03),
            (0xb2, 0x0a),
        ]
    );

    let mut notify = [0xa5u8; NOTIFY_BYTES];
    assert_eq!(notify_request(&mut notify, &change), Some(0xd4));
    assert_eq!(
        nonzero(&notify),
        [
            (0, 3),
            (1, 0x13),
            (2, 0x0a),
            (4, 0x1b),
            (0x14, 0x10),
            (0x15, 0xaf),
            (0x16, 0x13),
            (0x20, 0xb0),
            (0x21, 0xc4),
            (0x22, 0x12),
            (0x2c, 0xc8),
            (0x2d, 0x61),
            (0x2e, 0x0d),
            (0x38, 0x80),
            (0x39, 0x4f),
            (0x3a, 0x12),
            (0x44, 0x60),
            (0x45, 0x3d),
            (0x46, 0x08),
            (0x50, 0x10),
            (0x51, 0xbb),
            (0x52, 0x11),
            (0x5c, 0x60),
            (0x5d, 0x3d),
            (0x5e, 0x08),
            (0x68, 0x10),
            (0x69, 0x5c),
            (0x6a, 0x0c),
            (0x74, 3),
        ]
    );

    let mut load = [0xa5u8; LOAD_BYTES];
    assert_eq!(controller_request(&mut load, false), Some(0x20));
    assert_eq!(
        nonzero(&load),
        [(1, 0x0d), (2, 0x0a), (4, 0x1b), (0x10, 3), (0x1c, 4)]
    );
    assert_eq!(controller_request(&mut load, true), Some(0x20));
    assert_eq!(
        nonzero(&load),
        [
            (1, 0x0d),
            (2, 0x0a),
            (4, 0x1b),
            (0x10, 3),
            (0x14, 2),
            (0x1c, 4)
        ]
    );
}

fn entry(kind: u32, mhz: u32, uv: u32) -> [u8; VF_ENTRY_BYTES] {
    let mut out = [0u8; VF_ENTRY_BYTES];
    out[..4].copy_from_slice(&kind.to_le_bytes());
    out[0xc..0x10].copy_from_slice(&mhz.to_le_bytes());
    out[0x10..].copy_from_slice(&uv.to_le_bytes());
    out
}

/// B3's curve at 33 C around the two operating points the original chose
/// (index 49: 1297 MHz, index 66: 1530 MHz), flat below and rising above.
fn curve(select: &mut VfSelect, at_66: u32) {
    for index in 0..NAFLL_POINTS {
        let mhz = match index {
            0..=43 => 405 + index * 18,
            44 => 1215,
            45 => 1230,
            46 => 1245,
            47 => 1267,
            48 => 1282,
            49 => 1297,
            50..=65 => 1312 + (index - 50) * 14,
            66 => at_66,
            _ => (1545 + (index - 67) * 7).min(1762),
        };
        select.feed(index, &entry(3, mhz, GRID_BASE_UV + index * GRID_STEP_UV));
    }
    select.feed(128, &entry(2, 877, 656_250));
    select.feed(129, &entry(2, 810, 650_000));
    select.feed(130, &entry(2, 1080, 700_000));
    select.feed(131, &entry(2, 1325, 781_250));
}

#[test]
fn selection_reproduces_the_originals_operating_points() {
    let mut select = VfSelect::new(1_290_000, 1_068_750);
    curve(&mut select, 1530);
    assert_eq!(
        select.finish(),
        Ok(Change {
            voltage_uv: 756_250,
            floor_uv: 656_250,
            clocks_khz: [1_290_000, 1_230_000, 1_200_000, 1_162_000],
        })
    );
    let mut select = VfSelect::new(1_530_000, 1_068_750);
    curve(&mut select, 1530);
    assert_eq!(
        select.finish(),
        Ok(Change {
            voltage_uv: 862_500,
            floor_uv: 656_250,
            clocks_khz: [1_530_000, 1_447_000, 1_417_000, 1_372_000],
        })
    );
    // One grid step colder the same point no longer reaches 1530 MHz.
    let mut select = VfSelect::new(1_530_000, 1_068_750);
    curve(&mut select, 1522);
    assert_eq!(select.finish().map(|c| c.voltage_uv), Ok(868_750));
    // An idle target keeps the rail the fixed domains need.
    let mut select = VfSelect::new(135_000, 1_068_750);
    curve(&mut select, 1530);
    assert_eq!(
        select.finish(),
        Ok(Change {
            voltage_uv: 656_250,
            floor_uv: 656_250,
            clocks_khz: [135_000, 555_000, 555_000, 555_000],
        })
    );
}

#[test]
fn selection_respects_the_ceiling_and_refuses_malformed_curves() {
    // 1762 MHz is the top of the curve; a target above it falls back to the
    // highest point under the ceiling.
    let mut select = VfSelect::new(1_900_000, 900_000);
    curve(&mut select, 1530);
    let change = select.finish().unwrap();
    assert_eq!(change.voltage_uv, 900_000);
    assert_eq!(change.clocks_khz[0], 1_582_500);

    let mut select = VfSelect::new(1_530_000, 1_068_750);
    for index in 0..NAFLL_POINTS {
        select.feed(index, &entry(3, 1000, GRID_BASE_UV + index * GRID_STEP_UV));
    }
    assert_eq!(select.finish(), Err(CurveError::Shape)); // no fixed points

    let mut select = VfSelect::new(1_530_000, 1_068_750);
    curve(&mut select, 1200); // frequency drops along the grid
    assert_eq!(select.finish(), Err(CurveError::Shape));

    let mut select = VfSelect::new(1_530_000, 1_068_750);
    select.feed(0, &entry(3, 405, GRID_BASE_UV + 1));
    assert_eq!(select.finish(), Err(CurveError::Shape));
}

#[test]
fn limits_reply_is_range_checked() {
    let mut reply = [0u8; LIMITS_BYTES];
    reply[0x10..0x14].copy_from_slice(&1_068_750u32.to_le_bytes());
    reply[0x14..0x18].copy_from_slice(&619_977u32.to_le_bytes());
    assert_eq!(
        parse_limits(&reply),
        Some(Limits {
            ceiling_uv: 1_068_750,
            minimum_uv: 619_977
        })
    );
    reply[0x10..0x14].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(parse_limits(&reply), None);
    assert_eq!(parse_limits(&reply[..0x50]), None);
    assert_eq!(duty_uv(160, 91), Some(868_750));
    assert_eq!(duty_uv(160, 0x43), Some(718_750));
    assert_eq!(duty_uv(159, 91), None);
}

fn build_seed(regions: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&SEED_MAGIC);
    out.extend_from_slice(&SEED_VERSION.to_le_bytes());
    out.extend_from_slice(&[0; 8]); // size, checksum
    out.extend_from_slice(&(FINGERPRINT_REGISTERS.len() as u32).to_le_bytes());
    out.extend_from_slice(&(regions.len() as u32).to_le_bytes());
    for (index, register) in FINGERPRINT_REGISTERS.iter().enumerate() {
        out.extend_from_slice(&register.to_le_bytes());
        out.extend_from_slice(&(0x1000 + index as u32).to_le_bytes());
    }
    for (offset, bytes) in regions {
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    }
    for (_, bytes) in regions {
        out.extend_from_slice(bytes);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    let size = out.len() as u32;
    out[12..16].copy_from_slice(&size.to_le_bytes());
    let sum = fnv1a(&out[20..]);
    out[16..20].copy_from_slice(&sum.to_le_bytes());
    out
}

fn complete_regions() -> Vec<(u32, Vec<u8>)> {
    let mut regions: Vec<(u32, Vec<u8>)> = GROUPS
        .iter()
        .map(|g| (g.surface, Vec::from([1, 0xff, g.class, 0, 1, 0, 0])))
        .collect();
    regions.push((VF_STATUS, Vec::from([5, 0xff, VF_CLASS, 0, 0x84])));
    regions.sort_by_key(|r| r.0);
    regions
}

#[test]
fn seed_round_trip_and_refusals() {
    let regions = complete_regions();
    let bytes = build_seed(&regions);
    let seed = Seed::parse(&bytes).unwrap();
    assert_eq!(seed.regions(), 23);
    for (index, (offset, data)) in regions.iter().enumerate() {
        assert_eq!(seed.region(index), Some((*offset, data.as_slice())));
    }
    assert_eq!(seed.region(23), None);
    assert_eq!(seed.fingerprint(8), Some((0x02_164c, 0x1008)));
    assert_eq!(seed.fingerprint(9), None);

    let mut flipped = bytes.clone();
    *flipped.last_mut().unwrap() ^= 1;
    assert_eq!(Seed::parse(&flipped).unwrap_err(), SeedError::Checksum);
    assert_eq!(
        Seed::parse(&bytes[..bytes.len() - 4]).unwrap_err(),
        SeedError::Truncated
    );

    // A group without its header region.
    let mut missing = complete_regions();
    missing.retain(|r| r.0 != 0x07_9500);
    assert_eq!(
        Seed::parse(&build_seed(&missing)).unwrap_err(),
        SeedError::Missing(0x03)
    );

    // Bytes outside every group window (the command queues) are refused.
    let mut outside = complete_regions();
    outside.insert(0, (0x8200, Vec::from([1, 2, 3, 4])));
    assert_eq!(
        Seed::parse(&build_seed(&outside)).unwrap_err(),
        SeedError::Region
    );

    // A region that runs past its window.
    let mut long = complete_regions();
    let at = long.iter().position(|r| r.0 == 0x1e_4b50).unwrap();
    long[at].1 = std::vec![0x13; 0x811];
    long[at].1[..4].copy_from_slice(&[1, 0xff, 0x13, 0]);
    assert_eq!(
        Seed::parse(&build_seed(&long)).unwrap_err(),
        SeedError::Region
    );

    // A header of the wrong class at a group's start.
    let mut wrong = complete_regions();
    let at = wrong.iter().position(|r| r.0 == 0x1e_5770).unwrap();
    wrong[at].1[2] = 0x13;
    assert_eq!(
        Seed::parse(&build_seed(&wrong)).unwrap_err(),
        SeedError::Region
    );
}

#[test]
fn a_plan_is_followed_once_it_has_settled() {
    let point = |uv: u32, khz: u32| Change {
        voltage_uv: uv,
        floor_uv: 800_000,
        clocks_khz: [khz, 1_447_500, 1_372_500, 1_417_500],
    };
    let applied = point(1_062_500, 1_725_000);
    let other = point(1_068_750, 1_732_500);
    let third = point(1_056_250, 1_717_500);

    // The same point as applied is never a change.
    let mut settle = Settle::new();
    assert!(!settle.follow(&applied, &applied, 3, false));
    assert!(!settle.follow(&applied, &applied, 3, true));

    // Flapping between two neighbours changes nothing, however long it lasts.
    for _ in 0..20 {
        assert!(!settle.follow(&applied, &other, 3, false));
        assert!(!settle.follow(&applied, &applied, 3, false));
    }

    // Two different plans in turn do not add up either.
    assert!(!settle.follow(&applied, &other, 3, false));
    assert!(!settle.follow(&applied, &third, 3, false));
    assert!(!settle.follow(&applied, &other, 3, false));

    // The same plan three times in a row is followed, and then counts anew.
    assert!(!settle.follow(&applied, &other, 3, false));
    assert!(settle.follow(&applied, &other, 3, false));
    assert!(!settle.follow(&applied, &other, 3, false));

    // What the operator asked for is followed at once; 0 and 1 mean at once too.
    assert!(Settle::new().follow(&applied, &third, 3, true));
    assert!(Settle::new().follow(&applied, &third, 1, false));
    assert!(Settle::new().follow(&applied, &third, 0, false));
}

#[test]
fn the_rail_may_sit_a_few_steps_either_side_of_the_request() {
    // Read back on two cards after accepted changes: one step below.
    assert!(rail_follows(1_056_250, 1_050_000));
    assert!(rail_follows(1_068_750, 1_062_500));
    assert!(rail_follows(850_000, 850_000));
    assert!(rail_follows(850_000, 875_000));
    assert!(rail_follows(850_000, 825_000));
    // A rail that is somewhere else did not follow.
    assert!(!rail_follows(850_000, 881_250));
    assert!(!rail_follows(850_000, 818_750));
    assert!(!rail_follows(1_068_750, 718_750));
    assert!(!rail_follows(850_000, 0));
    assert!(rail_follows(12_500, 0));
}

#[test]
fn interleaved_first_open_requests_are_well_formed() {
    // The six INIT-client commands the origin sends between the Pmgr groups
    // and the Volt groups, captured through VFIO on GPU1 on 2026-12-05.
    // request + scratch must reproduce the origin's element heap size.
    assert_eq!(INTERLEAVED.len(), 6);
    let mut high = 0;
    for raw in INTERLEAVED.iter() {
        assert!(raw.request.len() >= 0x10);
        assert_eq!(raw.request[4], STATUS_PRESET);
        assert!(raw.request[1] < 0x22);
        if raw.high {
            high += 1;
        }
    }
    assert_eq!(high, 1, "only the I2C function 0x20 goes to the HPQ");
    let heap = |raw: &RawRequest| (raw.request.len() + raw.scratch.len() + 0x17) & !3;
    assert_eq!(
        (INTERLEAVED[0].request.len(), INTERLEAVED[0].scratch.len()),
        (0x14, 0x20)
    );
    assert_eq!(heap(&INTERLEAVED[0]), 0x48);
    assert_eq!(
        (INTERLEAVED[1].request.len(), INTERLEAVED[1].scratch.len()),
        (0x1c, 0)
    );
    assert_eq!(heap(&INTERLEAVED[1]), 0x30);
    assert_eq!(
        (INTERLEAVED[2].request.len(), INTERLEAVED[2].scratch.len()),
        (0x1c, 0)
    );
    assert_eq!(heap(&INTERLEAVED[2]), 0x30);
    assert_eq!(
        (INTERLEAVED[3].request.len(), INTERLEAVED[3].scratch.len()),
        (0x40, 0)
    );
    assert_eq!(heap(&INTERLEAVED[3]), 0x54);
    assert_eq!(
        (INTERLEAVED[4].request.len(), INTERLEAVED[4].scratch.len()),
        (0x10, 0xb0)
    );
    assert_eq!(heap(&INTERLEAVED[4]), 0xd4);
    assert_eq!(INTERLEAVED[4].request[0] & 3, 2, "Perf-range flag form");
    assert_eq!(
        (INTERLEAVED[5].request.len(), INTERLEAVED[5].scratch.len()),
        (0xd4, 0)
    );
    assert_eq!(heap(&INTERLEAVED[5]), 0xe8);

    assert_eq!(PERF_CLASS19.len(), 0x44);
    assert_eq!(PERF_CLASS19[1], UNIT_PERF);
    assert_eq!(PERF_CLASS19[0x10], 0x19);
    assert_eq!(PERF_CLASS19[0x11], 1);
}
