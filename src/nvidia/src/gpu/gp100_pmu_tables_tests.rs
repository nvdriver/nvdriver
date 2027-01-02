use super::*;
extern crate std;
use std::vec;
use std::vec::Vec;

// ------------------------------------------------------------------ synthetic VBIOS images

const BIT: usize = 0x40;
const PDATA: usize = 0x100;

/// A ROM with BIT 'P' v2 (data at `PDATA`, 0x80 bytes) whose slots in `slots` point at the
/// given tables, a DCB whose I2C table (at 0x300) holds one device (type 0x4e, address 0x80)
/// in entries of `i2c_es` bytes, and the extra `bytes` written at their offsets.
fn image(i2c_es: u8, slots: &[(usize, usize)], bytes: &[(usize, &[u8])]) -> Vec<u8> {
    let mut rom = vec![0u8; 0x1000];
    rom[BIT..BIT + 6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
    rom[BIT + 8..BIT + 11].copy_from_slice(&[12, 6, 1]);
    rom[BIT + 12..BIT + 18].copy_from_slice(&[b'P', 2, 0x80, 0, 0x00, 0x01]);
    rom[0x36..0x38].copy_from_slice(&0x200u16.to_le_bytes());
    rom[0x212..0x214].copy_from_slice(&0x300u16.to_le_bytes());
    rom[0x300..0x304].copy_from_slice(&[0x20, 4, 1, i2c_es]);
    rom[0x304..0x306].copy_from_slice(&[0x4e, 0x80]);
    for &(slot, at) in slots {
        rom[PDATA + slot..PDATA + slot + 4].copy_from_slice(&(at as u32).to_le_bytes());
    }
    for &(at, data) in bytes {
        rom[at..at + data.len()].copy_from_slice(data);
    }
    rom
}

fn vbios(rom: &[u8]) -> Vbios<'_> {
    Vbios::new(rom, BIT as u32, 0xffff, 0).unwrap()
}

fn group_index(class: u8) -> usize {
    GROUPS.iter().position(|g| g.class == class).unwrap()
}

/// What `emit` writes for the group of `class`, or `None` when it refuses the table.
fn run(rom: &[u8], class: u8) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; GROUPS[group_index(class)].region as usize];
    emit(&vbios(rom), group_index(class), &mut |at, b| {
        buf[at as usize] = b
    })?;
    Some(buf)
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

#[test]
fn vpstate_refuses_a_header_it_does_not_read_as_the_layout() {
    // version, header, entry, count, sub-entry, sub-entries
    let cases: [([u8; 6], bool); 7] = [
        ([0x20, 12, 2, 1, 4, 2], true),
        ([0x20, 11, 2, 1, 4, 2], false),
        ([0x21, 12, 2, 1, 4, 2], false),
        ([0x20, 10, 2, 1, 4, 2], false),
        ([0x20, 12, 0, 1, 4, 2], false),
        ([0x20, 12, 2, 1, 3, 2], false),
        ([0x20, 11, 2, 1, 4, 2], false),
    ];
    for (header, ok) in cases {
        let rom = image(1, &[(0x38, 0x400)], &[(0x400, &header[..])]);
        assert_eq!(run(&rom, 0x1b).is_some(), ok, "{header:?}");
    }
}

#[test]
fn vpstate_refuses_a_present_entry_after_a_gap() {
    // Three entries of 2 + 4 * 2 bytes after a 12-byte header: the first is absent (0xff), so
    // the present entries would not sit at the VBIOS positions the named indices name.
    let rom = image(
        1,
        &[(0x38, 0x400)],
        &[
            (0x400, &[0x20, 12, 2, 3, 4, 2][..]),
            (0x408, &[2][..]),
            (0x40c, &[0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0][..]),
            (0x416, &[0, 0, 0x00, 0x01, 0, 0, 0, 0, 0, 0][..]),
            (0x420, &[0, 0, 0x00, 0x02, 0, 0, 0, 0, 0, 0][..]),
        ],
    );
    assert!(run(&rom, 0x1b).is_none());
}

#[test]
fn vpstate_numbers_present_entries_by_their_vbios_position() {
    // Two present entries and an absent third: the mask is 0b11, and record k is VBIOS entry k
    // (0x40 and 0x150), so a named index of 1 names the second record.
    let rom = image(
        1,
        &[(0x38, 0x400)],
        &[
            (0x400, &[0x20, 12, 2, 3, 4, 2][..]),
            (0x40c, &[0, 0, 0x00, 0x01, 0, 0, 0, 0, 0, 0][..]),
            (0x408, &[1][..]),
            (0x416, &[0, 0, 0x00, 0x02, 0, 0, 0, 0, 0, 0][..]),
            (0x420, &[0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0][..]),
        ],
    );
    let buf = run(&rom, 0x1b).expect("a VPSTATE table with a trailing absent entry");
    assert_eq!(u32_at(&buf, 4), 2);
    assert_eq!(buf[8], 0b11);
    assert_eq!(buf[0x28], 1);
    assert_eq!(
        u32_at(&buf, 0x40 + usize::from(buf[0x28]) * 0x110 + 0x0c),
        512
    );
    assert_eq!(u32_at(&buf, 0x40), 3);
    assert_eq!(u32_at(&buf, 0x48), 1);
    assert_eq!(u32_at(&buf, 0x150), 3);
    assert_eq!(u32_at(&buf, 0x158), 1);
    assert_eq!(u32_at(&buf, 0x260), 0);
}

#[test]
fn pwr_sensors_name_their_i2c_device_by_vbios_index() {
    // I2C table: entry 0 absent, entries 1 and 2 are INA3221s at 0x80 and 0x82. Sensor 0 names
    // device 1 and sensor 1 names device 2; each record keeps its device index at +0x0c.
    let mut rom = image(
        2,
        &[(0x28, 0x400)],
        &[
            (0x400, &[0x20, 4, 13, 2][..]),
            (0x404, &[1, 1, 1][..]),
            (0x411, &[1, 2, 1][..]),
        ],
    );
    rom[0x302] = 3;
    rom[0x304..0x306].copy_from_slice(&[0xff, 0x00]);
    rom[0x306..0x308].copy_from_slice(&[0x4e, 0x80]);
    rom[0x308..0x30a].copy_from_slice(&[0x4e, 0x82]);
    let sensors = run(&rom, 0x27).expect("two I2C power sensors");
    assert_eq!(u32_at(&sensors, 0x20), 0x4e);
    assert_eq!(sensors[0x20 + 0x0c], 1);
    assert_eq!(u32_at(&sensors, 0x20 + 0x3f0), 0x4e);
    assert_eq!(sensors[0x20 + 0x3f0 + 0x0c], 2);
    // The I2C slots are the VBIOS indices too: slot 0 absent, slots 1 and 2 hold the devices.
    let i2c = run(&rom, 0x2a).expect("the I2C devices");
    // The header spans 3 slots (highest present index + 1), not the 2 present entries.
    assert_eq!(u16::from_le_bytes([i2c[4], i2c[5]]), 3);
    assert_eq!(i2c[8], 0b110);
    assert_eq!(u32_at(&i2c, 0x10), 0);
    assert_eq!(u32_at(&i2c, 0x20), 0x4e);
    assert_eq!(i2c[0x20 + 5], 1);
    assert_eq!(i2c[0x30 + 5], 2);
}

#[test]
fn i2c_devices_refuse_an_entry_too_narrow_to_hold_an_address() {
    assert!(run(&image(1, &[], &[]), 0x2a).is_none());
    let buf = run(&image(2, &[], &[]), 0x2a).expect("a two-byte entry");
    assert_eq!(u32_at(&buf, 0x10), 0x4e);
    assert_eq!(buf[8], 1);
}

#[test]
fn pwr_equation_refuses_a_type_it_has_no_layout_for() {
    let with = |ty: u8| {
        image(
            1,
            &[(0x40, 0x400), (0x6c, 0x600)],
            &[
                (0x400, &[0x20, 4, 25, 1][..]),
                (0x404, &[ty][..]),
                (0x600, &[0x20, 4][..]),
            ],
        )
    };
    assert!(run(&with(0x05), 0x26).is_some());
    assert!(run(&with(0xfe), 0x26).is_none());
}

#[test]
fn pwr_equation_header_spans_to_its_highest_populated_slot() {
    // Two entries of 25 bytes; only entry 1 (type 0x05) is populated, so the mask is 0b10 and
    // the slot span is 2, not the population count of 1.
    let rom = image(
        1,
        &[(0x40, 0x400), (0x6c, 0x600)],
        &[
            (0x400, &[0x20, 4, 25, 2][..]),
            (0x41d, &[0x05][..]),
            (0x600, &[0x20, 4][..]),
        ],
    );
    let buf = run(&rom, 0x26).expect("a sparse PWR_EQUATION table");
    assert_eq!(u16::from_le_bytes([buf[4], buf[5]]), 2);
    assert_eq!(u32_at(&buf, 8), 0b10);
}

#[test]
fn pwr_sensor_refuses_a_type_it_has_no_layout_for() {
    let with = |ty: u8| {
        image(
            1,
            &[(0x28, 0x400)],
            &[(0x400, &[0x20, 4, 13, 1][..]), (0x404, &[ty, 9][..])],
        )
    };
    let mut rom = with(0x02);
    assert_eq!(u32_at(&run(&rom, 0x27).unwrap(), 0x20), 9);
    rom[0x405] = 0xa9;
    assert_eq!(u32_at(&run(&rom, 0x27).unwrap(), 0x20), 9);
    rom[0x405] = 0;
    assert!(run(&rom, 0x27).is_none());
    assert!(run(&with(0x09), 0x27).is_none());
}

#[test]
fn ina3221_requires_fixed_point_shunts_and_preserves_scale() {
    let mut rom = image(
        2,
        &[(0x28, 0x400)],
        &[(0x400, &[0x20, 4, 21, 1][..]), (0x404, &[1, 0, 2][..])],
    );
    assert!(run(&rom, 0x27).is_none());
    rom[0x406] = 3;
    for (size, scale, expected) in [
        (21, 0, 0x1000),
        (21, 0x2000, 0x2000),
        (13, 0x2000, 0x1000),
    ] {
        rom[0x402] = size;
        rom[0x415..0x417].copy_from_slice(&u16::to_le_bytes(scale));
        let buf = run(&rom, 0x27).unwrap();
        assert_eq!(u32_at(&buf, 0x44), expected);
        for c in 0..3 {
            assert_eq!(u32_at(&buf, 0x2e + 4 * c), 1);
        }
    }
}

#[test]
fn pwr_device_refuses_missing_synthetic_targets() {
    let mut rom = image(
        1,
        &[(0x3c, 0x400)],
        &[
            (0x400, &[0x20, 4, 16, 3][..]),
            (0x404, &[1][..]),
            (0x424, &[2][..]),
            (0x432, &[0, 1][..]),
        ],
    );
    assert!(run(&rom, 0x28).is_none());
    assert!(pwr_device_status_shape(&vbios(&rom)).is_none());
    rom[0x414] = 1;
    assert!(run(&rom, 0x28).is_some());
    assert_eq!(pwr_device_status_shape(&vbios(&rom)), Some((7, 2)));

    // A second summation claims the same synthetic entries 0 and 1.
    rom[0x403] = 4;
    rom[0x434] = 2;
    rom[0x443] = 1;
    assert!(run(&rom, 0x28).is_none());
    assert!(pwr_device_status_shape(&vbios(&rom)).is_none());
}

#[test]
fn pwr_device_smasks_relationship_entries_not_the_channels_they_name() {
    // [O] stock 580 super-surface on two Tesla P100-PCIE-16GB (surface 0x22de0): the
    // sub-group header carries one bit per PWR_CHRELATIONSHIP entry whose type byte is 1
    // and top = highest such entry index + 1. VBIOS 86.00.41.00.06 has chIdx 3,4,5,2,1,2,0
    // at entries 0..6 and stock writes smask 0x7f, top 7. This table's chIdx values differ
    // from the entry indices, so marking channels instead of entries would give a
    // different header (and the dependentChMask sums would not match either).
    // Table: v2.0, hs 6, es 22, n 4; ch0/ch1 type 2 over entry ranges [0,1] and [1,2];
    // ch2/ch3 type 1; relationships: entry 0 -> ch 3 (+0x1000), entry 1 -> ch 2 (-0x1000),
    // entry 2 empty (type 0).
    let mut table = vec![0x20, 6, 22, 4, 6, 3];
    let mut ch0 = vec![0u8; 22];
    ch0[0] = 0x02;
    ch0[14] = 0;
    ch0[15] = 1;
    let mut ch1 = vec![0u8; 22];
    ch1[0] = 0x02;
    ch1[14] = 1;
    ch1[15] = 2;
    let mut ch2 = vec![0u8; 22];
    ch2[0] = 0x01;
    let mut ch3 = vec![0u8; 22];
    ch3[0] = 0x01;
    table.extend_from_slice(&ch0);
    table.extend_from_slice(&ch1);
    table.extend_from_slice(&ch2);
    table.extend_from_slice(&ch3);
    // Relationships: (type, chIdx, weight FXP4.12 LE).
    table.extend_from_slice(&[1, 5, 0x00, 0x10, 0x00, 0x00]);
    table.extend_from_slice(&[1, 2, 0x00, 0xf0, 0xff, 0xff]);
    table.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let rom = image(1, &[(0x3c, 0x400)], &[(0x400, &table)]);
    assert!(run(&rom, 0x28).is_none());
    let mut rom = rom;
    rom[0x400 + 6 + 4 * 22 + 1] = 3;
    let buf = run(&rom, 0x28).expect("a PWR_DEVICE v2.0 table with relationships");
    rom[0x405] = 1;
    assert!(run(&rom, 0x28).is_none());
    // Sub-group header at 0x30 + 32*0x150: type-1 entries 0 and 1 -> smask 0b11 (entry
    // indices) and top 2; NOT 1<<3|1<<2 = 0x0c (the channels) and NOT top 4.
    let sub = 0x30 + 32 * 0x150;
    assert_eq!(u32_at(&buf, sub), 0x00ff_ff01);
    assert_eq!(u32_at(&buf, sub + 8), 0b11);
    assert_eq!(u32_at(&buf, sub + 4) & 0xffff, 2);
    // Entry slots keep the VBIOS position and name the channel at +4.
    assert_eq!(u32_at(&buf, sub + 0x10 + 4), 3);
    assert_eq!(u32_at(&buf, sub + 0x10 + 8), 0x1000);
    assert_eq!(u32_at(&buf, sub + 0x10 + 0x40 + 4), 2);
    assert_eq!(u32_at(&buf, sub + 0x10 + 0x40 + 8), 0xffff_f000);
    // The channels feed dependentChMask (+0x20): ch0 over entries [0,1] -> ch 3 and 2;
    // ch1 over entries [1,2] -> ch 2 (entry 2 is empty, no bit).
    assert_eq!(u32_at(&buf, 0x30 + 0x20), 0b1100);
    assert_eq!(u32_at(&buf, 0x30 + 0x150 + 0x20), 0b100);
}

#[test]
fn pstate_refuses_a_header_shorter_than_the_fields_it_reads() {
    // version, header, bytes per sub-entry, count, sub-entry, sub-entries
    let with_header = |hs: u8| image(1, &[(0x00, 0x400)], &[(0x400, &[0x10, hs, 3, 1, 6, 0][..])]);
    assert!(run(&with_header(0), 0x1c).is_none());
    assert!(run(&with_header(6), 0x1c).is_some());
}

#[test]
fn vfe_refuses_a_header_without_byte_6_and_a_type_it_has_no_layout_for() {
    // One variable of `var_type` and one equation of `equ_type` after a `hdr`-byte header.
    let vfe_rom = |hdr: u8, var_type: u8, equ_type: u8| {
        let mut var = vec![0u8; 22];
        var[0] = var_type;
        let mut equ = vec![0u8; 24];
        equ[0] = equ_type;
        let (v, e) = (0x400 + usize::from(hdr), 0x400 + usize::from(hdr) + 22);
        image(
            1,
            &[(0x20, 0x400)],
            &[(0x400, &[0, hdr, 22, 1, 24, 1][..]), (v, &var), (e, &equ)],
        )
    };
    let short = image(1, &[(0x20, 0x400)], &[(0x400, &[1, 1, 22, 0, 24, 1][..])]);
    assert!(run(&short, 0x1a).is_none());
    assert!(run(&vfe_rom(6, 0, 1), 0x1a).is_some());
    // Byte 6 is the group-header field, so a 6-byte header would read variable 0's type there.
    assert!(run(&vfe_rom(6, 0, 0), 0x19).is_none());
    assert!(run(&vfe_rom(7, 0, 0), 0x19).is_some());
    assert!(run(&vfe_rom(7, 0xfe, 0), 0x19).is_none());
    assert!(run(&vfe_rom(7, 0, 0xfe), 0x1a).is_none());
    // Type 4 is counted but not sent: the one equation type with no object.
    assert!(run(&vfe_rom(7, 0, 4), 0x1a).is_some());
}

#[test]
fn pwr_sensor_refuses_a_device_that_emits_no_i2c_object() {
    let with_device = |ty: u8| {
        let mut rom = image(
            2,
            &[(0x28, 0x400)],
            &[(0x400, &[0x20, 4, 13, 1][..]), (0x404, &[1, 0, 1][..])],
        );
        rom[0x304] = ty;
        rom
    };
    assert!(run(&with_device(0x4e), 0x27).is_some());
    assert!(run(&with_device(0x44), 0x27).is_none());
    assert!(run(&with_device(0xff), 0x27).is_none());
    let mut rom = with_device(0x4e);
    rom[0x302] = 33;
    rom[0x344] = 0x4e;
    rom[0x405] = 32;
    assert!(run(&rom, 0x27).is_none());
}

#[test]
fn pwr_device_refuses_a_relationship_stride_below_six() {
    let with_stride = |rel_es: u8| {
        let mut table = vec![0x20, 6, 22, 1, rel_es, 1];
        let mut ch = vec![0u8; 22];
        ch[0] = 0x01;
        table.extend_from_slice(&ch);
        table.extend_from_slice(&[0u8; 6]);
        image(1, &[(0x3c, 0x400)], &[(0x400, &table)])
    };
    assert!(run(&with_stride(6), 0x28).is_some());
    assert!(run(&with_stride(5), 0x28).is_none());
}

#[test]
fn pwr_device_keeps_the_normalized_coefficient_and_the_vbios_scale_apart() {
    let mut table = vec![0x20, 6, 22, 1, 0, 0];
    let mut ch = vec![0u8; 22];
    ch[0] = 0x01;
    ch[6..8].copy_from_slice(&0x2000u16.to_le_bytes());
    table.extend_from_slice(&ch);
    let rom = image(1, &[(0x3c, 0x400)], &[(0x400, &table)]);
    let buf = run(&rom, 0x28).expect("a PWR_DEVICE table with one channel");
    assert_eq!(u32_at(&buf, 0x30 + 0x0c), 0x1000);
    assert_eq!(u32_at(&buf, 0x30 + 0x18), 0x2000);
}

#[test]
fn pwr_policy_refuses_populated_entries_above_its_sixteen_slots() {
    let with_rows = |rows: usize| {
        let mut policy = vec![0x30, 0x1f, 42, rows as u8, 0, 0];
        policy.resize(0x1f, 0);
        for _ in 0..rows {
            let mut entry = vec![0u8; 42];
            entry[0] = 0x04;
            policy.extend_from_slice(&entry);
        }
        image(
            1,
            &[(0x2c, 0x400), (0x4c, 0x800), (0x44, 0x820)],
            &[(0x400, &policy), (0x800, &[0, 0, 3, 0][..])],
        )
    };
    assert!(run(&with_rows(16), 0x29).is_some());
    assert!(run(&with_rows(17), 0x29).is_none());
    let mut rom = with_rows(2);
    rom[0x41f] = 0x2a;
    assert!(run(&rom, 0x29).is_none());
    rom[0x40a] = 1;
    assert!(run(&rom, 0x29).is_some());
}

#[test]
fn tgp_limits_read_only_the_3x_policy_layout() {
    let with_version = |version: u8| {
        let mut table = vec![version, 0x0c, 14, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut entry = vec![0u8; 14];
        entry[2..6].copy_from_slice(&100_000u32.to_le_bytes());
        entry[6..10].copy_from_slice(&250_000u32.to_le_bytes());
        entry[10..14].copy_from_slice(&250_000u32.to_le_bytes());
        table.extend_from_slice(&entry);
        image(1, &[(0x2c, 0x400)], &[(0x400, &table)])
    };
    assert_eq!(
        pwr_policy_tgp_limits(&vbios(&with_version(0x30))),
        Some((100_000, 250_000, 250_000))
    );
    assert_eq!(pwr_policy_tgp_limits(&vbios(&with_version(0x20))), None);
}

/// Oracle report: NV_RS_P100_ORACLE=<dir> holding card-*/prom.bin and card-*/surface0-*.bin
/// (stock super-surface). Prints every group's differing bytes; asserts nothing.
#[test]
fn p100_oracle_report() {
    let Ok(dir) = std::env::var("NV_RS_P100_ORACLE") else {
        return;
    };
    let mut cards: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    cards.sort();
    for card in cards {
        let rom = std::fs::read(card.join("prom.bin")).unwrap();
        let surf_path = std::fs::read_dir(&card)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("surface0-")
            })
            .unwrap();
        let surf = std::fs::read(surf_path).unwrap();
        let bit = (0..rom.len() - 4)
            .find(|&i| &rom[i..i + 4] == b"BIT\0")
            .unwrap() as u32
            - 2;
        let vb = Vbios::new(&rom, bit, 0xf400, 0x2d500 - 0xf400).expect("BIT 'P' found");
        std::println!("== {}", card.display());
        let mut total = 0;
        for (i, g) in GROUPS.iter().enumerate() {
            let mut buf = vec![0u8; g.region as usize];
            let ok = emit(&vb, i, &mut |at, byte| buf[at as usize] = byte).is_some();
            if let Ok(out) = std::env::var("NV_RS_P100_DUMP") {
                let name = card.file_name().unwrap().to_string_lossy().into_owned();
                std::fs::create_dir_all(std::format!("{out}/{name}")).unwrap();
                std::fs::write(std::format!("{out}/{name}/{:06x}.bin", g.surface), &buf).unwrap();
            }
            let s = &surf[g.surface as usize..g.surface as usize + buf.len()];
            let d: Vec<usize> = (0..buf.len()).filter(|&k| buf[k] != s[k]).collect();
            total += d.len();
            std::println!(
                "GROUP class {:02x}: emit={} differ {} (stock nz {})",
                g.class,
                ok,
                d.len(),
                s.iter().filter(|b| **b != 0).count()
            );
            if ok {
                for &k in d.iter().take(64) {
                    std::println!("   +{:#06x}: ours {:02x} stock {:02x}", k, buf[k], s[k]);
                }
            }
        }
        std::println!("TOTAL differ {}", total);
    }
}
