use super::*;
extern crate std;
use std::vec;
use std::vec::Vec;

/// Builds every group into a buffer laid out like the super-surface.
fn build(vb: &Vbios<'_>) -> Vec<(usize, Vec<u8>)> {
    let mut out = Vec::new();
    for (i, g) in GROUPS.iter().enumerate() {
        let mut buf = vec![0u8; g.region as usize];
        emit(vb, i, &mut |at, byte| buf[at as usize] = byte).expect("group builds");
        out.push((g.surface as usize, buf));
    }
    out
}

/// Bytes that differ from stock on the reference card: none since 3 Dec (all nine
/// groups byte-identical; several fields are [O] constants, see the module).
const UNRESOLVED_BYTES: usize = 0;

/// Needs the reference card's VBIOS and stock super-surface (not in the repo; stock bytes
/// are not redistributed): NV_RS_V100_VBIOS=<vbios.rom> NV_RS_V100_SURF=<surface.bin>,
/// the surface being the super-surface read back after stock's ninth group SET.
/// The legacy image is 0xe400 bytes and the extended image starts at 0x1fc00 there.
#[test]
fn matches_reference_stock_surface_when_fixture_present() {
    let (Ok(rom), Ok(surf)) = (
        std::env::var("NV_RS_V100_VBIOS"),
        std::env::var("NV_RS_V100_SURF"),
    ) else {
        return;
    };
    let rom = std::fs::read(rom).unwrap();
    let surf = std::fs::read(surf).unwrap();
    let bit = (0..rom.len() - 4)
        .find(|&i| &rom[i..i + 4] == b"BIT\0")
        .unwrap() as u32
        - 2;
    let vb = Vbios::new(&rom, bit, 0xe400, 0x1fc00 - 0xe400).expect("BIT 'P' found");
    let mut differ = 0;
    for ((surface, buf), g) in build(&vb).iter().zip(GROUPS.iter()) {
        let d = buf
            .iter()
            .zip(&surf[*surface..*surface + buf.len()])
            .filter(|(a, b)| a != b)
            .count();
        std::println!("class {:02x}: {} bytes differ of {}", g.class, d, buf.len());
        differ += d;
    }
    assert_eq!(differ, UNRESOLVED_BYTES);
}

#[test]
fn refuses_an_empty_image_without_panicking() {
    let rom = [0u8; 64];
    assert!(Vbios::new(&rom, 0, 0, 0).is_none());
}

/// A pseudo-random VBIOS whose BIT 'P' slots (and the DCB I2C device table) point at
/// in-ROM tables with small headers, so the serializers run on junk entries. Bytes lean
/// towards small values so entry types hit the cases the serializers handle.
fn random_rom(seed: u64) -> Vec<u8> {
    const LEN: usize = 0x4000;
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut rom = vec![0u8; LEN];
    for b in rom.iter_mut() {
        let r = next();
        *b = if r & 1 == 0 {
            (r >> 8) as u8 % 8
        } else {
            (r >> 8) as u8
        };
    }
    // BIT header at 0 (12 bytes, 6-byte tokens, one token): 'P' v2, 0x70 bytes at 0x40.
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    // DCB at 0x20; its I2C device table pointer (+0x12) is the eleventh table below.
    rom[0x36..0x38].copy_from_slice(&0x20u16.to_le_bytes());
    let slots = [0x00, 0x20, 0x28, 0x2c, 0x38, 0x3c, 0x40, 0x44, 0x4c, 0x6c];
    let mut k = 0;
    while k <= slots.len() {
        let at = 0x100 + k * 0x600;
        if k < slots.len() {
            let p = 0x40 + slots[k];
            rom[p..p + 4].copy_from_slice(&(at as u32).to_le_bytes());
        } else {
            rom[0x32..0x34].copy_from_slice(&(at as u16).to_le_bytes());
        }
        // Header: size 6..=9, then sizes and counts that pass the guards most of the time.
        let r = next();
        rom[at + 1] = 6 + (r % 4) as u8;
        let mut j = 2;
        while j < 6 {
            rom[at + j] = (next() % 48) as u8;
            j += 1;
        }
        k += 1;
    }
    rom
}

/// Junk VBIOS tables: every group is refused or written inside its region, never a
/// panic (an overflowing offset or shift panics here, as tests build with overflow
/// checks), and every serializer really writes on some inputs, so the check is live.
#[test]
fn writes_stay_inside_each_region() {
    let mut written = [0usize; GROUPS.len()];
    let mut seed = 1u64;
    while seed <= 4000 {
        let rom = random_rom(seed);
        let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).expect("token found");
        for (i, g) in GROUPS.iter().enumerate() {
            let mut n = 0usize;
            let _ = emit(&vb, i, &mut |at, _| {
                assert!(at < g.region, "class {:02x} wrote {at:#x}", g.class);
                n += 1;
            });
            written[i] += n;
        }
        // The copy-out shape and the SET group come from one reading of the table.
        if let Some((mask, _)) = pwr_device_status_shape(&vb) {
            let mut hdr = [0u8; 12];
            let idx = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
            if emit(&vb, idx, &mut |at, b| {
                if (at as usize) < hdr.len() {
                    hdr[at as usize] = b;
                }
            })
            .is_some()
            {
                assert_eq!(hdr[8..12], mask.to_le_bytes());
            }
        }
        seed += 1;
    }
    for (g, n) in GROUPS.iter().zip(written) {
        assert!(n > 0, "class {:02x} never wrote a byte", g.class);
    }
}

/// Stock's twelve recorded requests (the nine SETs and three PWR_DEVICE copy-outs) have
/// these non-zero bytes and lengths, nothing else. [O]
#[test]
fn requests_match_the_recorded_stock_requests() {
    let stock: [(usize, u8, u8, u8); 10] = [
        (0x434, 0x13, 0x1c, 0),
        (0x124, 0x13, 0x1b, 0),
        (0x1f4, 0x13, 0x19, 0),
        (0x124, 0x13, 0x1a, 0),
        (0x24, 0x18, 0x2a, 0),
        (0x44, 0x18, 0x26, 0),
        (0x404, 0x18, 0x27, 0),
        (0x164, 0x18, 0x28, 0),
        (0x1f4, 0x18, 0x29, 0),
        (0x74, 0x18, 0x28, 1),
    ];
    for (cmd, &(len, unit, class, copy_out)) in stock.iter().enumerate() {
        assert_eq!(request_len(cmd), Some(len), "cmd {cmd}");
        assert!(len <= REQUEST_MAX);
        for i in 0..len {
            let want = match i {
                1 => unit,
                4 => 0x1b,
                0x10 => class,
                0x11 => copy_out,
                _ => 0,
            };
            assert_eq!(request_byte(cmd, i), want, "cmd {cmd} byte {i:#x}");
        }
    }
    assert_eq!(request_len(COPY_OUT_CMD + 1), None);
}

/// Stock's copy-out region on the reference card has exactly nine non-zero bytes. [O]
#[test]
fn copy_out_region_matches_the_recorded_stock_span() {
    let mut nonzero = Vec::new();
    for i in 0..COPY_OUT.region as usize {
        let b = copy_out_byte(0x83, 7, i);
        if b != 0 {
            nonzero.push((i, b));
        }
    }
    assert_eq!(
        nonzero,
        vec![
            (0, 0x01),
            (1, 0xff),
            (2, 0x28),
            (4, 0x08),
            (8, 0x83),
            (0xc10, 0x01),
            (0xc11, 0xff),
            (0xc12, 0xff),
            (0xc14, 0x07),
        ]
    );
}

#[test]
fn status_shape_matches_reference_card_when_fixture_present() {
    let Ok(rom) = std::env::var("NV_RS_V100_VBIOS") else {
        return;
    };
    let rom = std::fs::read(rom).unwrap();
    let bit = (0..rom.len() - 4)
        .find(|&i| &rom[i..i + 4] == b"BIT\0")
        .unwrap() as u32
        - 2;
    let vb = Vbios::new(&rom, bit, 0xe400, 0x1fc00 - 0xe400).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), Some((0x83, 7)));
}

/// A BIT header at 0 with one 'P' v2 token whose data (at 0x40) is `p_size` bytes long.
fn rom_with_p(p_size: u16) -> Vec<u8> {
    let mut rom = vec![0u8; 0x400];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    let [lo, hi] = p_size.to_le_bytes();
    rom[12..18].copy_from_slice(&[0x50, 2, lo, hi, 0x40, 0]);
    rom
}

#[test]
fn table_slots_past_the_declared_p_data_are_absent() {
    let mut rom = rom_with_p(4);
    // Slot 0x3c holds a plausible in-ROM pointer, but the token declares 4 data bytes.
    rom[0x40 + 0x3c..0x40 + 0x40].copy_from_slice(&0x100u32.to_le_bytes());
    let vb = Vbios::new(&rom, 0, 0x400, 0).expect("token found");
    assert_eq!(vb.table(0x3c), None);
    assert_eq!(vb.table(0x00), Some(0));
    let mut rom = rom_with_p(0x40);
    rom[0x40 + 0x3c..0x40 + 0x40].copy_from_slice(&0x100u32.to_le_bytes());
    let vb = Vbios::new(&rom, 0, 0x400, 0).expect("token found");
    assert_eq!(vb.table(0x3c), Some(0x100));
}

#[test]
fn sparse_type_tables_are_refused() {
    let t = |types: &'static [u8]| move |k: usize| types.get(k).copied();
    assert_eq!(contiguous_count(3, t(&[1, 1, 0])), Some(2));
    assert_eq!(contiguous_count(3, t(&[2, 2, 2])), Some(3));
    assert_eq!(contiguous_count(3, t(&[0, 0, 0])), Some(0));
    assert_eq!(contiguous_count(3, t(&[1, 0, 1])), None);
    assert_eq!(contiguous_count(3, t(&[2, 0, 2])), None);
    assert_eq!(contiguous_count(3, t(&[1, 1])), None, "short table");
}

#[test]
fn pstate_sub_entries_that_spill_into_the_next_record_are_refused() {
    // P slot 0x00 -> pstate table at 0x100: header 6 bytes, base 3, 1 entry, sub 6 bytes.
    let pstate = |sn: u8| {
        let mut rom = rom_with_p(0x80);
        rom[0x40..0x44].copy_from_slice(&0x100u32.to_le_bytes());
        rom[0x100..0x106].copy_from_slice(&[0x10, 6, 3, 1, 6, sn]);
        rom
    };
    let pstate_index = GROUPS.iter().position(|g| g.class == 0x1c).unwrap();
    for (sn, fits) in [(86u8, true), (87, false)] {
        let mut rom = pstate(sn);
        rom.resize(0x2000, 0);
        let vb = Vbios::new(&rom, 0, 0x2000, 0).expect("token found");
        let built = emit(&vb, pstate_index, &mut |_, _| {});
        assert_eq!(built.is_some(), fits, "sn = {sn}");
    }
}

/// PWR_DEVICE slot count = highest device index + 1: 8 for the reference board's mask
/// (0x83), 16 for the #136 PCIe board's (0x83ff), where a fixed 8 faulted the PMU.
#[test]
fn pwr_device_slots_follow_the_highest_device() {
    assert_eq!(pwr_device_slots(0x83), 8);
    assert_eq!(pwr_device_slots(0x83ff), 16);
    assert_eq!(pwr_device_slots(0x1), 1);
    assert_eq!(pwr_device_slots(0x8000_0000), 32);
    assert_eq!(copy_out_byte(0x83ff, 7, 4), 16);
}

/// A PWR_DEVICE table (P slot 0x3c -> 0x100: header 6 bytes, 22-byte entries, 20 entries)
/// with these entry types and, for type 2, these input pairs.
fn rom_with_pwr_devices(types: &[u8], inputs: &[(usize, u8, u8)]) -> Vec<u8> {
    let mut rom = rom_with_p(0x80);
    rom[0x40 + 0x3c..0x40 + 0x40].copy_from_slice(&0x100u32.to_le_bytes());
    rom[0x100..0x106].copy_from_slice(&[0x20, 6, 22, 20, 0, 0]);
    for (i, &ty) in types.iter().enumerate() {
        rom[0x106 + i * 22] = ty;
    }
    for &(i, a, b) in inputs {
        rom[0x106 + i * 22 + 14] = a;
        rom[0x106 + i * 22 + 15] = b;
    }
    rom
}

fn pwr_device_header(rom: &[u8]) -> Option<[u8; 12]> {
    let vb = Vbios::new(rom, 0, rom.len() as u32, 0).expect("token found");
    let index = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
    let mut hdr = [0u8; 12];
    emit(&vb, index, &mut |at, b| {
        if (at as usize) < hdr.len() {
            hdr[at as usize] = b;
        }
    })?;
    Some(hdr)
}

#[test]
fn pwr_device_header_count_is_derived_from_the_table() {
    // The reference board's shape: devices 0, 1 (type 1) and 7 (type 2, inputs 5 and 6).
    let reference = rom_with_pwr_devices(&[1, 1, 0, 0, 0, 0, 0, 2], &[(7, 5, 6)]);
    let hdr = pwr_device_header(&reference).expect("reference shape builds");
    assert_eq!(hdr[4], 8);
    assert_eq!(hdr[8..12], 0x83u32.to_le_bytes());
    let vb = Vbios::new(&reference, 0, reference.len() as u32, 0).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), Some((0x83, 7)));

    // One type-2 device, a type-1 device at index 15: the count follows it to 16.
    let mut types = [0u8; 16];
    types[0] = 1;
    types[7] = 2;
    types[15] = 1;
    let wide = rom_with_pwr_devices(&types, &[(7, 5, 6)]);
    let hdr = pwr_device_header(&wide).expect("one type-2 device builds");
    assert_eq!(hdr[4], 16);
    assert_eq!(hdr[8..12], 0x8081u32.to_le_bytes());
}

/// The #136 PCIe board without a trailing `PWR_CHRELATIONSHIP` table: four type-2 devices
/// sharing inputs 1 and 2. Because the fallback sub-group is input-keyed and would collide,
/// we build the device-keyed slots and emit an empty sub-group header (count=0, mask=0)
/// with no colliding entries.
#[test]
fn several_type_2_devices_with_colliding_inputs_build_slots_only() {
    let rom = rom_with_pwr_devices(
        &[2, 2, 1, 1, 1, 1, 2, 2, 1, 1, 0, 0, 0, 0, 0, 1],
        &[(0, 0, 2), (1, 1, 3), (6, 1, 2), (7, 5, 6)],
    );
    // The SET group builds (header is present), even though inputs 1 and 2 collide.
    assert!(pwr_device_header(&rom).is_some());
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    // mask covers all four type-2 devices (0,1,6,7) plus the type-1 devices (2,3,4,5,8,9,15).
    // types: 2,2,1,1,1,1,2,2,1,1,0,0,0,0,0,1 -> mask bits 0-9 and 15 = 0x83FF; sub-group skipped -> top 0.
    assert_eq!(pwr_device_status_shape(&vb), Some((0x83FF, 0)));

    let index = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
    let mut buf = vec![0u8; GROUPS[index].region as usize];
    emit(&vb, index, &mut |at, b| buf[at as usize] = b).expect("emit ok");
    let sub = 0x30 + 32 * 0x150;
    assert_eq!(
        u32::from_le_bytes(buf[sub..sub + 4].try_into().unwrap()),
        0x00ff_ff01
    );
    assert_eq!(u16::from_le_bytes([buf[sub + 4], buf[sub + 5]]), 0);
    assert_eq!(
        u32::from_le_bytes(buf[sub + 8..sub + 12].try_into().unwrap()),
        0
    );
    assert!(buf[sub + 0x10..].iter().all(|&b| b == 0));
}

/// Several type-2 devices whose inputs are disjoint build fine: each input maps to its own
/// sub-group slot, so no entry is overwritten.
#[test]
fn several_type_2_devices_with_disjoint_inputs_build() {
    // Devices 0 and 7 are type 2; inputs (0,2) and (5,6) share nothing.
    let rom = rom_with_pwr_devices(&[2, 0, 0, 0, 0, 0, 0, 2], &[(0, 0, 2), (7, 5, 6)]);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    // mask: type-2 at index 0 and 7 -> 0x81; top = highest input + 1 = 7.
    assert_eq!(pwr_device_status_shape(&vb), Some((0x81, 7)));

    // A colliding pair without a relationship table builds slots only (sub-group count = 0).
    let rom = rom_with_pwr_devices(&[2, 0, 0, 0, 0, 0, 0, 2], &[(0, 0, 2), (7, 2, 6)]);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), Some((0x81, 0)));
}

#[test]
fn stock_v100_power_topology_relationships_match_capture() {
    let mut rom = rom_with_pwr_devices(
        &[2, 2, 1, 1, 1, 1, 2, 2, 1, 1, 0, 0, 0, 0, 0, 1],
        &[(0, 0, 2), (1, 1, 3), (6, 1, 2), (7, 5, 6)],
    );
    // 7 trailing PWR_CHRELATIONSHIP entries (2b1d = 6 bytes each) matching stock V100 capture.
    rom[0x104] = 6;
    rom[0x105] = 7;
    let rel_base = 0x106 + 20 * 22;
    let rels: [(u8, u8, u32); 7] = [
        (1, 3, 0x0000_1000),
        (1, 4, 0x0000_1000),
        (1, 5, 0x0000_1000),
        (1, 2, 0xffff_f000),
        (0, 0, 0x0000_0000),
        (1, 1, 0xffff_f000),
        (1, 0, 0x0000_1000),
    ];
    for (j, &(ty, ch, w)) in rels.iter().enumerate() {
        let r = rel_base + j * 6;
        rom[r] = ty;
        rom[r + 1] = ch;
        rom[r + 2..r + 6].copy_from_slice(&w.to_le_bytes());
    }

    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).expect("token found");
    let index = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
    let mut buf = vec![0u8; GROUPS[index].region as usize];
    emit(&vb, index, &mut |at, b| buf[at as usize] = b).expect("emit ok");

    let u32_at = |off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
    // Header: phys_mask = 0x833c, +0x1c = 0xff
    assert_eq!(u32_at(0x08), 0x83ff);
    assert_eq!(u32_at(0x18), 0x833c);
    assert_eq!(u32_at(0x1c), 0xff);
    // Transitive dependentChMask at +0x20 of type-2 slots 0, 1, 6, 7
    let slot_off = |i: usize| 0x30 + i * 0x150;
    assert_eq!(u32_at(slot_off(0) + 0x20), 0x38);
    assert_eq!(u32_at(slot_off(1) + 0x20), 0x34);
    assert_eq!(u32_at(slot_off(6) + 0x20), 0x30);
    assert_eq!(u32_at(slot_off(7) + 0x20), 0x3f);
    // Sub-group at 0x2a30 (surface 0x22de0)
    let sub = 0x30 + 32 * 0x150;
    let rel_off = |j: usize| sub + 0x10 + j * 0x40;
    assert_eq!(u32_at(sub), 0x00ff_ff01);
    assert_eq!(u16::from_le_bytes([buf[sub + 4], buf[sub + 5]]), 7);
    assert_eq!(u32_at(sub + 8), 0x6f);
    assert_eq!(u32_at(rel_off(0) + 4), 3);
    assert_eq!(u32_at(rel_off(0) + 8), 0x1000);
    assert_eq!(u32_at(rel_off(3) + 4), 2);
    assert_eq!(u32_at(rel_off(3) + 8), 0xffff_f000);
    assert_eq!(u32_at(rel_off(5) + 4), 1);
    assert_eq!(u32_at(rel_off(5) + 8), 0xffff_f000);
    assert_eq!(u32_at(rel_off(6) + 4), 0);
    assert_eq!(u32_at(rel_off(6) + 8), 0x1000);
}

#[test]
fn pwr_chrelationship_rejects_unknown_type_and_truncated_weight() {
    // Unknown relationship type (2 != WEIGHT) is refused by both shape and emit.
    let mut rom = rom_with_pwr_devices(&[1, 2], &[(1, 0, 0)]);
    rom[0x104] = 6;
    rom[0x105] = 1;
    let rel_base = 0x106 + 20 * 22;
    rom[rel_base] = 2; // unsupported relationship type
    rom[rel_base + 1] = 0;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), None);
    assert_eq!(pwr_device_header(&rom), None);

    // Valid type=1 but ROM truncated inside the 4-byte weight field: both shape and emit refuse.
    rom[rel_base] = 1;
    rom.truncate(rel_base + 4); // only 2 of 4 weight bytes present
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), None);
    assert_eq!(pwr_device_header(&rom), None);
}

#[test]
fn pwr_chrelationship_deep_transitive_dep_mask_reaches_fixed_point() {
    // Descending 6-level summation chain: ch0 -> ch5 -> ch4 -> ch3 -> ch2 -> ch1 (ch1 physical).
    // Because ch0 sits at index 0 before ch2..ch5, a single ascending pass only yields 0x30
    // ({5, 4}) for ch0; reaching 0x3e ({5, 4, 3, 2, 1}) exercises multiple fixed-point passes.
    let mut rom = rom_with_pwr_devices(
        &[2, 1, 2, 2, 2, 2],
        &[(0, 0, 0), (5, 1, 1), (4, 2, 2), (3, 3, 3), (2, 4, 4)],
    );
    rom[0x104] = 6;
    rom[0x105] = 5;
    let rel_base = 0x106 + 20 * 22;
    let rel_targets: [u8; 5] = [5, 4, 3, 2, 1];
    for (j, &target_ch) in rel_targets.iter().enumerate() {
        let r = rel_base + j * 6;
        rom[r] = 1;
        rom[r + 1] = target_ch;
        rom[r + 2..r + 6].copy_from_slice(&0x1000u32.to_le_bytes());
    }
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let index = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
    let mut buf = vec![0u8; GROUPS[index].region as usize];
    emit(&vb, index, &mut |at, b| buf[at as usize] = b).expect("emit ok");
    let u32_at = |off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
    // Header +0x1c preserves low-8 mask (0x3f here, 0x83 on SXM2, 0xff on PCIe).
    assert_eq!(u32_at(0x1c), 0x3f);
    // ch0 depends transitively on ch1..ch5 => mask 0x3e (single pass would only yield 0x30).
    let slot_off = |i: usize| 0x30 + i * 0x150;
    assert_eq!(u32_at(slot_off(0) + 0x20), 0x3e);
    assert_eq!(u32_at(slot_off(5) + 0x20), 0x1e);
}

#[test]
fn pwr_policy_tgp_limits_parses_stock_v100_pcie_and_rejects_invalid() {
    let mut rom = vec![0u8; 0x800];
    // BIT header at 0 (12 bytes, 6-byte tokens, 1 token): 'P' v2, 0x70 bytes at 0x40.
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    // Slot 0x2c (PWR_POLICY) -> table at 0x100.
    rom[0x40 + 0x2c..0x40 + 0x30].copy_from_slice(&0x100u32.to_le_bytes());
    let t = 0x100usize;
    let hs = 0x20usize;
    let es = 42usize;
    rom[t] = 0x30;
    rom[t + 1] = hs as u8;
    rom[t + 2] = es as u8;
    rom[t + 3] = 4; // 4 policy entries
    rom[t + 0x0a] = 2; // tgpPolicyIdx = 2 (stock V100-PCIE-32GB)
    let p2 = t + hs + 2 * es;
    rom[p2 + 2..p2 + 6].copy_from_slice(&100_000u32.to_le_bytes());
    rom[p2 + 6..p2 + 10].copy_from_slice(&250_000u32.to_le_bytes());
    rom[p2 + 10..p2 + 14].copy_from_slice(&250_000u32.to_le_bytes());

    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        pwr_policy_tgp_limits(&vb),
        Some((100_000, 250_000, 250_000))
    );

    // Unset tgpPolicyIdx (0xff) returns None.
    rom[t + 0x0a] = 0xff;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(pwr_policy_tgp_limits(&vb), None);

    // Inverted bounds (min > rated) return None.
    rom[t + 0x0a] = 2;
    rom[p2 + 2..p2 + 6].copy_from_slice(&300_000u32.to_le_bytes());
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(pwr_policy_tgp_limits(&vb), None);
}

#[test]
fn extract_vbios_vf_profile_parses_sxm2_and_pcie_and_clamps_volt_bounds() {
    let build_rom = |boost_mhz: u32, base_mhz: u32, vmin_uv: u32, vmax_uv: u32| {
        let mut rom = vec![0u8; 0x1000];
        rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
        rom[12..18].copy_from_slice(&[0x50, 2, 0x74, 0, 0x40, 0]);
        // Slot 0x00 (PSTATE) -> 0x100, Slot 0x38 (VPSTATE) -> 0x300, Slot 0x6c (VOLT_DEVICE) -> 0x500
        rom[0x40..0x44].copy_from_slice(&0x100u32.to_le_bytes());
        rom[0x40 + 0x38..0x40 + 0x3c].copy_from_slice(&0x300u32.to_le_bytes());
        rom[0x40 + 0x6c..0x40 + 0x70].copy_from_slice(&0x500u32.to_le_bytes());

        // PSTATE table at 0x100: 1 entry (P0), hs=6, bs=4, n=1, ss=6, sn=1
        rom[0x100..0x106].copy_from_slice(&[0x50, 6, 4, 1, 6, 1]);
        rom[0x106] = 0x0f; // P0
        rom[0x10a..0x10c].copy_from_slice(&(base_mhz as u16).to_le_bytes());
        let mm = 135u32 | (boost_mhz << 14);
        rom[0x10c..0x110].copy_from_slice(&mm.to_le_bytes());

        // VPSTATE table at 0x300: 2 entries (0=base, 1=boost), hs=10, es=4, n=2, ss=4, sn=1
        rom[0x300..0x30a].copy_from_slice(&[0x10, 10, 4, 2, 4, 1, 1, 1, 0, 1]);
        let r0 = 0x30a;
        rom[r0 + 4..r0 + 8].copy_from_slice(&base_mhz.to_le_bytes());
        let r1 = r0 + 8;
        rom[r1 + 4..r1 + 8].copy_from_slice(&boost_mhz.to_le_bytes());

        // VOLT_DEVICE table at 0x500: 1 entry, hs=4, es=28, n=1
        rom[0x500..0x504].copy_from_slice(&[0x10, 4, 28, 1]);
        rom[0x504] = 0x03; // PWM
        rom[0x504 + 8..0x504 + 12].copy_from_slice(&vmin_uv.to_le_bytes());
        rom[0x504 + 12..0x504 + 16].copy_from_slice(&vmax_uv.to_le_bytes());
        rom
    };

    // V100-SXM2: 1530 MHz -> NDIV 204; raw VBIOS [300 mV, 1300 mV] clamps to [650 mV, 1050 mV].
    let sxm2 = build_rom(1530, 1290, 300_000, 1_300_000);
    let vb_sxm2 = Vbios::new(&sxm2, 0, sxm2.len() as u32, 0).unwrap();
    let prof_sxm2 = extract_vbios_vf_profile(&vb_sxm2).expect("sxm2 vf profile");
    assert_eq!(prof_sxm2.boost_gpc_mhz, 1530);
    assert_eq!(prof_sxm2.base_gpc_mhz, 1290);
    assert_eq!(prof_sxm2.min_gpc_mhz, 135);
    assert_eq!(prof_sxm2.boost_gpc_ndiv, 204);
    assert_eq!(
        prof_sxm2.volt_min_uv,
        crate::gpu::pmu_volt::MIN_SAFE_VOLT_UV
    );
    assert_eq!(
        prof_sxm2.volt_max_uv,
        crate::gpu::pmu_volt::MAX_SAFE_VOLT_UV
    );

    // V100-PCIe: 1380 MHz -> NDIV 184; custom max ceiling 950 mV respected.
    let pcie = build_rom(1380, 1245, 650_000, 950_000);
    let vb_pcie = Vbios::new(&pcie, 0, pcie.len() as u32, 0).unwrap();
    let prof_pcie = extract_vbios_vf_profile(&vb_pcie).expect("pcie vf profile");
    assert_eq!(prof_pcie.boost_gpc_mhz, 1380);
    assert_eq!(prof_pcie.boost_gpc_ndiv, 184);
    assert_eq!(prof_pcie.volt_max_uv, 950_000);
}

#[test]
fn parse_fan_tables_extracts_cooler_policy_and_dcb_gpio_and_rejects_passive_zero_ptr() {
    use crate::gpu::fan_cooler::{
        pct_to_fxp16_16, PwmSource, COOLER_TYPE_ACTIVE_PWM, COOLER_TYPE_ACTIVE_PWM_TACH_CORR,
        POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM,
    };

    let mut rom = vec![0u8; 0x800];
    // BIT header at 0 (12 B, 6 B tokens, 1 token): 'P' v2, 0x70 bytes at 0x40.
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);

    // Passive board: BIT 'P' slot 0x58 == 0 is ConfirmedPassive (never reads ROM offset 0).
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let mut probe_cfg = crate::gpu::fan_cooler::VbiosFanConfig::EMPTY;
    assert_eq!(
        parse_fan_tables_into(&vb, &mut probe_cfg),
        VbiosFanParseResult::ConfirmedPassive
    );
    assert_eq!(parse_fan_tables(&vb), None);

    // DCB 4.1 header at 0x200 (pointer at ROM 0x36), signature at +6, GPIO table ptr at +0x0a -> 0x240.
    rom[0x36..0x38].copy_from_slice(&0x200u16.to_le_bytes());
    rom[0x200] = 0x41;
    rom[0x201] = 0x29;
    rom[0x200 + 6..0x200 + 10].copy_from_slice(&0x4edc_bdcbu32.to_le_bytes());
    rom[0x200 + 0x0a..0x200 + 0x0c].copy_from_slice(&0x240u16.to_le_bytes());

    // DCB 4.1 GPIO table at 0x240: ver=0x41, hdr=6, count=3, entry=5.
    // Entry 0: skipEntry (w0 & 0x40) for func=0x16 -> MUST be ignored (`_nv059910rm:2b6e40`).
    // Entry 1: pin=9, func=0x16 (FAN_PWM), mode/outHwEnum=0x59 (PMGR_FAN), active-low open-drain
    //          (off_data=0, on_data=0 -> inverted per `_nv030016rm`!).
    // Entry 2: pin=12, func=0x3d (FAN_TACH), mode=0x00.
    rom[0x240..0x246].copy_from_slice(&[0x41, 6, 3, 5, 0, 0]);
    let w0_skip: u32 = 3 | 0x40 | (0x16 << 8) | (0x5e << 16);
    rom[0x246..0x24a].copy_from_slice(&w0_skip.to_le_bytes());
    rom[0x24a] = 1 << 6; // on_data=1 (would be non-inverted if not skipped)
    let w0_pwm: u32 = 9 | (0x16 << 8) | (0x59 << 16);
    let w1_pwm: u8 = 0; // off_data=0, on_data=0 -> active-low open-drain -> inverted!
    rom[0x24b..0x24f].copy_from_slice(&w0_pwm.to_le_bytes());
    rom[0x24f] = w1_pwm;
    let w0_tach: u32 = 12 | (0x3d << 8);
    rom[0x250..0x254].copy_from_slice(&w0_tach.to_le_bytes());
    rom[0x254] = 0;

    // BIT 'P' slot 0x58 -> Fan Cooler Table 1.0 at 0x300 (hdr=9, entry=26 "2b6d", count=1).
    // Include dangling coolerIdx[1]=2 to verify M1 sanitization against cooler_mask.
    rom[0x40 + 0x58..0x40 + 0x5c].copy_from_slice(&0x300u32.to_le_bytes());
    rom[0x300..0x309].copy_from_slice(&[0x10, 9, 26, 1, 0, 2, 0xff, 0xff, 0]);
    let c0 = 0x309usize;
    rom[c0] = COOLER_TYPE_ACTIVE_PWM_TACH_CORR;
    rom[c0 + 1] = 0x03; // flags
    let p0: u32 = 30 | (100 << 8) | (0x3d << 16) | (2 << 24);
    let p1: u32 = 0x1000;
    let p2: u32 = 0x16 | (25_000 << 8);
    let p3: u32 = 1100 | (4900 << 16);
    let p4: u32 = 120 | (5000 << 16);
    // param5: unsigned pwmFloorLimitOffset=85%, maxFanPwm=100%
    let p5: u32 = 85 | (100 << 8);
    rom[c0 + 2..c0 + 6].copy_from_slice(&p0.to_le_bytes());
    rom[c0 + 6..c0 + 10].copy_from_slice(&p1.to_le_bytes());
    rom[c0 + 10..c0 + 14].copy_from_slice(&p2.to_le_bytes());
    rom[c0 + 14..c0 + 18].copy_from_slice(&p3.to_le_bytes());
    rom[c0 + 18..c0 + 22].copy_from_slice(&p4.to_le_bytes());
    rom[c0 + 22..c0 + 26].copy_from_slice(&p5.to_le_bytes());

    // Missing BIT 'P' slot 0x5c (policy table == 0) MUST disable OBJFAN (`_nv027163rm`).
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(parse_fan_tables(&vb), None);

    // BIT 'P' slot 0x5c -> Fan Policy Table 1.0 at 0x380 (hdr=6, entry=54 "3b1w12d1b", count=1).
    // Include dangling memory_policy_idx=3 to verify M1 sanitization.
    rom[0x40 + 0x5c..0x40 + 0x60].copy_from_slice(&0x380u32.to_le_bytes());
    rom[0x380..0x386].copy_from_slice(&[0x10, 6, 54, 1, 0, 3]);
    let pol0 = 0x386usize;
    rom[pol0] = POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM;
    // Exact stock `_nv013030rm` order: pv+1 = flags (bit0=!usePwm, bit1=stopSupp, bit2=stopEn),
    // pv+2 = coolerIdx (0), pv+3..5 = samplingPeriodms (200).
    rom[pol0 + 1] = 0b111; // use_pwm=false, fan_stop_supported=true, fan_stop_enable=true
    rom[pol0 + 2] = 0; // coolerIdx=0
    rom[pol0 + 3..pol0 + 5].copy_from_slice(&200u16.to_le_bytes());
    // d0: iirGainMin=0x111, iirGainMax=0x222
    rom[pol0 + 5..pol0 + 9].copy_from_slice(&(0x0111u32 | (0x0222 << 16)).to_le_bytes());
    // d1: iirGainShortTerm=0x333, iirFilterPower=3, iirLongTermSamplingRatio=5
    rom[pol0 + 9..pol0 + 13].copy_from_slice(&(0x0333u32 | (3 << 16) | (5 << 24)).to_le_bytes());
    // d2: upperHyst=4 (<<3=32), lowerHyst=8 (<<3=64)
    rom[pol0 + 13..pol0 + 17].copy_from_slice(&(4u32 | (8 << 16)).to_le_bytes());
    // d3: curve PWM % = [30, 60, 100]
    rom[pol0 + 17..pol0 + 21].copy_from_slice(&(30u32 | (60 << 8) | (100 << 16)).to_le_bytes());
    // d4..d6: curve (tj FXP11.5, rpm)
    rom[pol0 + 21..pol0 + 25].copy_from_slice(&(0x01e0u32 | (1100 << 16)).to_le_bytes());
    rom[pol0 + 25..pol0 + 29].copy_from_slice(&(0x03c0u32 | (2800 << 16)).to_le_bytes());
    rom[pol0 + 29..pol0 + 33].copy_from_slice(&(0x0550u32 | (4900 << 16)).to_le_bytes());
    // d7..d11 (es >= 53): fanStop fields + fanStopPwrTopologyIdx=4 + info=0x19
    rom[pol0 + 33..pol0 + 37].copy_from_slice(&(0x0100u32 | (0x0200 << 16)).to_le_bytes());
    rom[pol0 + 37..pol0 + 41].copy_from_slice(&0x1234u32.to_le_bytes());
    rom[pol0 + 41..pol0 + 45].copy_from_slice(&0x5678u32.to_le_bytes());
    rom[pol0 + 45..pol0 + 49].copy_from_slice(&(0x0044u32 | (4 << 16)).to_le_bytes());
    rom[pol0 + 49..pol0 + 53].copy_from_slice(&0x19u32.to_le_bytes());
    // pv+53 (es > 53): thermChIdx=2
    rom[pol0 + 53] = 2;

    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cfg = parse_fan_tables(&vb).expect("active GV100 fan tables parse");
    assert_eq!(cfg.cooler_mask(), 1);
    assert_eq!(cfg.policy_mask(), 1);
    assert_eq!(cfg.cooler_idx, [0, 0xff, 0xff, 0xff]); // dangling idx 2 sanitized to 0xff
    let cooler = cfg.coolers[0];
    assert!(cooler.active);
    assert_eq!(cooler.cooler_type, COOLER_TYPE_ACTIVE_PWM_TACH_CORR);
    assert_eq!(cooler.pwm_min_pct, 30);
    assert_eq!(cooler.pwm_max_pct, 100);
    assert!(cooler.tach_supported);
    assert_eq!(cooler.tach_gpio_pin, 12);
    assert_eq!(cooler.tach_rate, 2);
    assert_eq!(cooler.gpio_pin, 9); // entry 0 skipEntry ignored
    assert_eq!(cooler.pwm_source, PwmSource::PmgrFan);
    assert!(cooler.pwm_source_resolved);
    assert!(cooler.pwm_inverted); // active-low open-drain (on_data=0, off_data=0)
    assert_eq!(cooler.freq_hz, 25_000);
    assert_eq!(cooler.rpm_min, 1100);
    assert_eq!(cooler.rpm_max, 4900);
    assert_eq!(cooler.prop_gain, 120);
    assert_eq!(cooler.max_fan_min_hold_time_ms, 5000);
    assert_eq!(cooler.pwm_floor_offset_pct, 85); // unsigned u8
    assert_eq!(cooler.max_fan_pwm_pct, 100);

    assert_eq!(cfg.acoustic_policy_idx, 0);
    assert_eq!(cfg.memory_policy_idx, 0xff); // dangling idx 3 sanitized to 0xff
    let pol = cfg.policies[0];
    assert!(pol.active);
    assert_eq!(pol.cooler_idx, 0);
    assert_eq!(pol.sampling_period_ms, 200);
    assert!(!pol.use_pwm);
    assert!(pol.fan_stop_supported);
    assert!(pol.ctrl.fan_stop_enable);
    assert_eq!(pol.fan_stop_power_min_hold_time_ms, 4);
    assert_eq!(pol.fan_stop_pwr_topology_idx, 0x19);
    assert_eq!(pol.therm_ch_idx, 2);
    assert_eq!(pol.ctrl.iir_gain_min, 0x111);
    assert_eq!(pol.ctrl.iir_gain_max, 0x222);
    assert_eq!(pol.ctrl.iir_gain_short_term, 0x333);
    assert_eq!(pol.ctrl.iir_filter_power, 3);
    assert_eq!(pol.ctrl.iir_long_term_sampling_ratio, 5);
    assert_eq!(pol.ctrl.iir_filter_lower_hysteresis, 8 << 3);
    assert_eq!(pol.ctrl.iir_filter_upper_hysteresis, 4 << 3);
    assert_eq!(
        pol.ctrl.curve_pwm,
        [
            pct_to_fxp16_16(30),
            pct_to_fxp16_16(60),
            pct_to_fxp16_16(100)
        ]
    );
    assert_eq!(pol.ctrl.curve_tj, [0x01e0 << 3, 0x03c0 << 3, 0x0550 << 3]);
    assert_eq!(pol.ctrl.curve_rpm, [1100, 2800, 4900]);
    assert_eq!(pol.ctrl.fan_stop_lower_limit, 0x0100 << 3);
    assert_eq!(pol.ctrl.fan_stop_upper_limit, 0x0200 << 3);
    assert_eq!(pol.ctrl.fan_stop_lower_hysteresis, 0x1234);
    assert_eq!(pol.ctrl.fan_stop_upper_hysteresis, 0x5678);
    assert_eq!(pol.ctrl.fan_stop_iir_gain_power, 0x0044);

    // Policy es == 53 defaults thermChIdx to 0xff while preserving fanStopPowerMinHoldTimems=4 & pwrTopologyIdx=0x19.
    rom[0x382] = 53;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cfg53 = parse_fan_tables(&vb).unwrap();
    assert_eq!(cfg53.policies[0].fan_stop_power_min_hold_time_ms, 4);
    assert_eq!(cfg53.policies[0].fan_stop_pwr_topology_idx, 0x19);
    assert_eq!(cfg53.policies[0].therm_ch_idx, 0xff);

    // Policy es == 33 defaults fanStopPowerMinHoldTimems to 0, fanStopPwrTopologyIdx to 0xff, and thermChIdx to 0xff.
    rom[0x382] = 33;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cfg33 = parse_fan_tables(&vb).unwrap();
    assert_eq!(cfg33.policies[0].fan_stop_power_min_hold_time_ms, 0);
    assert_eq!(cfg33.policies[0].fan_stop_pwr_topology_idx, 0xff);
    assert_eq!(cfg33.policies[0].therm_ch_idx, 0xff);

    // Policy es < 33 is rejected as ParseFailed (must not be treated as ConfirmedPassive).
    rom[0x382] = 32;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb, &mut probe_cfg),
        VbiosFanParseResult::ParseFailed
    );
    assert_eq!(parse_fan_tables(&vb), None);

    // Policy referencing an inactive coolerIdx (1) with non-empty policy table is ParseFailed.
    rom[0x382] = 33;
    rom[pol0 + 2] = 1;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb, &mut probe_cfg),
        VbiosFanParseResult::ParseFailed
    );
    assert_eq!(parse_fan_tables(&vb), None);
    rom[pol0 + 2] = 0;

    // Type 1 cooler (`ACTIVE_PWM`) ignores propGain / pwmFloorLimitOffset (`_nv013029rm`),
    // and absent param5 (`es < 26`) leaves `max_fan_pwm_pct == 0` (`_nv013029rm` 0x2b4224).
    rom[c0] = COOLER_TYPE_ACTIVE_PWM;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cfg_ty1 = parse_fan_tables(&vb).unwrap();
    assert_eq!(cfg_ty1.coolers[0].prop_gain, 0);
    assert_eq!(cfg_ty1.coolers[0].pwm_floor_offset_pct, 0);
    assert_eq!(cfg_ty1.coolers[0].max_fan_pwm_pct, 100);
    rom[0x302] = 22;
    let vb22 = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cfg_es22 = parse_fan_tables(&vb22).unwrap();
    assert_eq!(cfg_es22.coolers[0].max_fan_pwm_pct, 0);

    // Unresolved tach GPIO func clears `tach_supported` (`_nv027034rm`).
    let saved_tach_func = rom[c0 + 4];
    rom[c0 + 4] = 0x99;
    let vb_notach = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cfg_notach = parse_fan_tables(&vb_notach).unwrap();
    assert_eq!(cfg_notach.coolers[0].tach_gpio_pin, 0xff);
    assert!(!cfg_notach.coolers[0].tach_supported);
    rom[c0 + 4] = saved_tach_func;

    // Truncated cooler entry (`es = 24` cut off past ROM end) is rejected while keeping the
    // mandatory policy table intact before it so only the cooler length boundary is exercised.
    {
        let mut rom_t = rom.clone();
        // Place policy table at 0x300 (6 + 54 = 60 bytes) and cooler table at 0x380 (9 + 24 bytes).
        let pol_bytes: std::vec::Vec<u8> = rom[0x380..0x380 + 60].to_vec();
        let mut cool_bytes: std::vec::Vec<u8> = rom[0x300..0x300 + 33].to_vec();
        cool_bytes[2] = 24;
        rom_t[0x300..0x300 + 60].copy_from_slice(&pol_bytes);
        rom_t[0x380..0x380 + 33].copy_from_slice(&cool_bytes);
        rom_t[0x40 + 0x5c..0x40 + 0x60].copy_from_slice(&0x300u32.to_le_bytes());
        rom_t[0x40 + 0x58..0x40 + 0x5c].copy_from_slice(&0x380u32.to_le_bytes());

        let exact_len = 0x380 + 9 + 24;
        let vb_exact = Vbios::new(&rom_t[..exact_len], 0, exact_len as u32, 0).unwrap();
        assert!(parse_fan_tables(&vb_exact).is_some());

        let trunc_len = exact_len - 1;
        let vb_trunc = Vbios::new(&rom_t[..trunc_len], 0, trunc_len as u32, 0).unwrap();
        assert_eq!(
            parse_fan_tables_into(&vb_trunc, &mut probe_cfg),
            VbiosFanParseResult::ParseFailed
        );
        assert_eq!(parse_fan_tables(&vb_trunc), None);
    }

    // Unsupported DCB header version (0x30) is rejected by rom_dcb::parse_header before reading GPIO.
    rom[0x200] = 0x30;
    let vb_dcb30 = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cfg_dcb30 = parse_fan_tables(&vb_dcb30).unwrap();
    assert!(!cfg_dcb30.coolers[0].pwm_source_resolved);
    assert_eq!(cfg_dcb30.coolers[0].gpio_pin, 0xff);
    assert!(!cfg_dcb30.coolers[0].tach_supported);
    rom[0x200] = 0x41;

    // Policy with enable bit (0x04) set but capability bit (0x02) clear clears fan_stop_enable.
    let saved_pflags = rom[pol0 + 1];
    rom[pol0 + 1] = 0x04;
    let vb_nostop = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cfg_nostop = parse_fan_tables(&vb_nostop).unwrap();
    assert!(!cfg_nostop.policies[0].fan_stop_supported);
    assert!(!cfg_nostop.policies[0].ctrl.fan_stop_enable);
    rom[pol0 + 1] = saved_pflags;

    // Out-of-bounds non-zero fan table pointer is ParseFailed (not ConfirmedPassive).
    let saved_cooler_ptr = [
        rom[0x40 + 0x58],
        rom[0x40 + 0x59],
        rom[0x40 + 0x5a],
        rom[0x40 + 0x5b],
    ];
    rom[0x40 + 0x58..0x40 + 0x5c].copy_from_slice(&0xffffu32.to_le_bytes());
    let vb_oob = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_oob, &mut probe_cfg),
        VbiosFanParseResult::ParseFailed
    );
    rom[0x40 + 0x58..0x40 + 0x5c].copy_from_slice(&saved_cooler_ptr);

    // BIT 'P' token length boundary checks:
    // - p_len == 0x58 (slot 0x58 starts at end) -> absent -> ConfirmedPassive
    // - p_len == 0x5a (slot 0x58 truncated to 2 bytes) -> ParseFailed
    // - p_len == 0x5e (valid cooler at 0x58, slot 0x5c truncated to 2 bytes) -> ParseFailed
    // - p_len == 0x5c with zero cooler ptr (slot 0x5c absent) -> ConfirmedPassive
    // - p_len == 0x5e with zero cooler ptr (slot 0x5c truncated to 2 bytes) -> ParseFailed
    let saved_p_len = [rom[14], rom[15]];
    rom[14..16].copy_from_slice(&0x58u16.to_le_bytes());
    let vb_short_absent = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_short_absent, &mut probe_cfg),
        VbiosFanParseResult::ConfirmedPassive
    );
    rom[14..16].copy_from_slice(&0x5au16.to_le_bytes());
    let vb_trunc_cooler_ptr = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_trunc_cooler_ptr, &mut probe_cfg),
        VbiosFanParseResult::ParseFailed
    );
    rom[14..16].copy_from_slice(&0x5eu16.to_le_bytes());
    let vb_trunc_policy_ptr = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_trunc_policy_ptr, &mut probe_cfg),
        VbiosFanParseResult::ParseFailed
    );
    rom[0x40 + 0x58..0x40 + 0x5c].copy_from_slice(&0u32.to_le_bytes());
    rom[14..16].copy_from_slice(&0x5cu16.to_le_bytes());
    let vb_zero_cooler_absent_policy = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_zero_cooler_absent_policy, &mut probe_cfg),
        VbiosFanParseResult::ConfirmedPassive
    );
    rom[14..16].copy_from_slice(&0x5eu16.to_le_bytes());
    let vb_zero_cooler_trunc_policy = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_zero_cooler_trunc_policy, &mut probe_cfg),
        VbiosFanParseResult::ParseFailed
    );
    // With full BIT 'P' length and zero cooler ptr:
    // - valid policy table header/bounds -> ConfirmedPassive (no active cooler required)
    // - zero policy ptr -> ConfirmedPassive
    // - truncated policy table (policy ptr at last byte of ROM) -> ParseFailed
    rom[14..16].copy_from_slice(&saved_p_len);
    let vb_zero_cooler_valid_policy = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_zero_cooler_valid_policy, &mut probe_cfg),
        VbiosFanParseResult::ConfirmedPassive
    );
    let saved_policy_ptr = [
        rom[0x40 + 0x5c],
        rom[0x40 + 0x5d],
        rom[0x40 + 0x5e],
        rom[0x40 + 0x5f],
    ];
    rom[0x40 + 0x5c..0x40 + 0x60].copy_from_slice(&0u32.to_le_bytes());
    let vb_zero_both = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_zero_both, &mut probe_cfg),
        VbiosFanParseResult::ConfirmedPassive
    );
    let last_byte_ptr = (rom.len() - 1) as u32;
    rom[0x40 + 0x5c..0x40 + 0x60].copy_from_slice(&last_byte_ptr.to_le_bytes());
    let vb_zero_cooler_bad_policy_hdr = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb_zero_cooler_bad_policy_hdr, &mut probe_cfg),
        VbiosFanParseResult::ParseFailed
    );
    rom[0x40 + 0x5c..0x40 + 0x60].copy_from_slice(&saved_policy_ptr);
    rom[0x40 + 0x58..0x40 + 0x5c].copy_from_slice(&saved_cooler_ptr);

    // Disabled cooler entry (type == 0) yields ConfirmedPassive.
    rom[c0] = 0;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        parse_fan_tables_into(&vb, &mut probe_cfg),
        VbiosFanParseResult::ConfirmedPassive
    );
    assert_eq!(parse_fan_tables(&vb), None);
}
