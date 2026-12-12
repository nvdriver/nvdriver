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
        // Header: realistic header size (slot 0x2c `PWR_POLICY` v3x needs >= 31..=39) plus
        // sizes and counts that pass the guards most of the time.
        let r = next();
        rom[at + 1] = if k < slots.len() && slots[k] == 0x2c {
            36 + (r % 8) as u8
        } else {
            6 + (r % 4) as u8
        };
        let mut j = 2;
        while j < 6 {
            rom[at + j] = (next() % 48) as u8;
            j += 1;
        }
        if k < slots.len() && slots[k] == 0x2c {
            rom[at + 2] = 42 + (next() % 16) as u8; // es >= 42
            rom[at + 3] = (next() % 16) as u8; // n <= 15
            rom[at + 8] = 10; // rel_es
            rom[at + 9] = (next() % 8) as u8; // rel_n
            rom[at + 0x22] = 13; // viol_es
            rom[at + 0x23] = (next() % 4) as u8; // viol_n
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

/// Builds a synthetic Quadro GV100 / TITAN V VBIOS image with extended-ROM remapping,
/// DCB 4.1 GPIO table, and BIT 'P' v2 VOLT_RAIL (`+0x68`), VOLT_DEVICE (`+0x6c`), and
/// VOLT_POLICY (`+0x70`) tables.
fn synthetic_gv100_volt_rom(base_uv: i32, scale_uv: i32, boot_uv: u32) -> (Vec<u8>, u32, u32) {
    let base = 0x0400u32;
    let expansion = 0x0200u32;
    let mut rom = vec![0u8; 0x1000];
    // BIT header at 0x00, 'P' v2 token (size 0x74) at 0x40.
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x74, 0, 0x40, 0]);

    // DCB 4.1 header at 0x100 (legacy image <= base), GPIO table at 0x180.
    rom[0x36..0x38].copy_from_slice(&0x0100u16.to_le_bytes());
    rom[0x100] = 0x41; // DCB version 4.1
    rom[0x101] = 0x29; // header size
    rom[0x102] = 0x01; // entry count
    rom[0x103] = 0x08; // entry size
    rom[0x106..0x10a].copy_from_slice(&0x4edc_bdcbu32.to_le_bytes());
    rom[0x10a..0x10c].copy_from_slice(&0x0180u16.to_le_bytes()); // GPIO table ptr

    // DCB 4.1 GPIO table at 0x180: ver=0x41, hs=6, ecnt=2, esz=6.
    rom[0x180..0x186].copy_from_slice(&[0x41, 6, 2, 6, 0, 0]);
    // Entry 0: pin=7, func=0x33 (PWM_VID), output_hw_enum=0x5b (bits 23:16), input_hw_enum=0x1f (bits 28:24),
    // flags off_data=1 (bit4), off_en=0 (bit5), on_data=1 (bit6), on_en=1 (bit7) -> word1=0x00d0.
    let g0_w0: u32 = 7 | (0x33 << 8) | (0x5b << 16) | (0x1f << 24);
    let g0_w1: u16 = 0x00d0;
    rom[0x186..0x18a].copy_from_slice(&g0_w0.to_le_bytes());
    rom[0x18a..0x18c].copy_from_slice(&g0_w1.to_le_bytes());
    // Entry 1: unused (func=0xff).
    rom[0x18c..0x190].copy_from_slice(&0x0000_ff00u32.to_le_bytes());

    // Extended-ROM logical pointers (> base = 0x400), landing at ptr + 0x200 in `rom`:
    let rail_ptr = 0x0480u32; // physical 0x0680
    let dev_ptr = 0x0500u32; // physical 0x0700
    let pol_ptr = 0x0600u32; // physical 0x0800
    rom[0x40 + 0x68..0x40 + 0x6c].copy_from_slice(&rail_ptr.to_le_bytes());
    rom[0x40 + 0x6c..0x40 + 0x70].copy_from_slice(&dev_ptr.to_le_bytes());
    rom[0x40 + 0x70..0x40 + 0x74].copy_from_slice(&pol_ptr.to_le_bytes());

    // VOLT_RAIL v2x at physical 0x680: ver=0x20, hs=5, es=31, n=1, raw_hal=0 (SINGLE_RAIL).
    let rt = (rail_ptr + expansion) as usize;
    rom[rt..rt + 5].copy_from_slice(&[0x20, 5, 31, 1, 0]);
    let re = rt + 5;
    rom[re..re + 4].copy_from_slice(&boot_uv.to_le_bytes());
    rom[re + 0x04] = 0x03; // relLimit lo = 3
    rom[re + 0x05] = 0xff; // altRelLimit lo
    rom[re + 0x06] = 0x04; // ovLimit lo = 4
    rom[re + 0x07] = 0xff; // voltMargin lo
    rom[re + 0x08] = 0xff; // voltScaleExp lo
    rom[re + 0x09] = 0x00; // leakagePwrEquIdx = 0 (`_nv000915rm` +0x09 -> `0x2a` -> PMU `+0x10`)
    rom[re + 0x0a] = 0xff; // dynamicPwrEquIdx (`_nv000915rm` +0x0a -> `0x2b` -> PMU `+0x13`)
    rom[re + 0x0b] = 0x05; // vminLimit lo = 5
    rom[re + 0x0c] = 0xff; // reserved
    rom[re + 0x0d..re + 0x11].copy_from_slice(&0x0000_0001u32.to_le_bytes()); // clkDomainsProgMask = 1
    rom[re + 0x11] = 0x01; // adcDevMask = 1
    rom[re + 0x12] = 0x06; // adcVfeEquIdx0 lo = 6
    rom[re + 0x13] = 0xff; // adcVfeEquIdx1 lo
    rom[re + 0x14] = 0xff; // baVminVoltDevIdx = 0xff
                           // High bytes at +0x17..+0x1e for 31B v2x entries.
    rom[re + 0x17] = 0x00; // relLimit = 0x0003
    rom[re + 0x18] = 0xff; // altRelLimit = 0xffff
    rom[re + 0x19] = 0x00; // ovLimit = 0x0004
    rom[re + 0x1a] = 0xff; // voltMargin = 0xffff
    rom[re + 0x1b] = 0xff; // voltScaleExp = 0xffff
    rom[re + 0x1c] = 0x00; // vminLimit = 0x0005
    rom[re + 0x1d] = 0x00; // adcVfeEquIdx0 = 0x0006
    rom[re + 0x1e] = 0xff; // adcVfeEquIdx1 = 0xffff

    // VOLT_DEVICE v1x at physical 0x700: ver=0x10, hs=4, es=32, n=2 (slot 0 DEFAULT, slot 1 SLEEP).
    let dt = (dev_ptr + expansion) as usize;
    rom[dt..dt + 4].copy_from_slice(&[0x10, 4, 32, 2]);
    let d0 = dt + 4;
    rom[d0] = 0x02; // VBIOS PWM -> PMU type 3
    rom[d0 + 1] = 0x00; // domainIdx 0 (LOGIC)
    rom[d0 + 2..d0 + 4].copy_from_slice(&128u16.to_le_bytes());
    rom[d0 + 4..d0 + 8].copy_from_slice(&675_000u32.to_le_bytes()); // i2cDevIdx=0, freq=675kHz
    rom[d0 + 8..d0 + 12].copy_from_slice(&500_000u32.to_le_bytes()); // min = 500mV, op=0->1 DEFAULT
    rom[d0 + 12..d0 + 16].copy_from_slice(&1_037_500u32.to_le_bytes()); // max = 1037.5mV
    let base24 = (base_uv as u32) & 0x00ff_ffff;
    let scale24 = (scale_uv as u32) & 0x00ff_ffff;
    rom[d0 + 16..d0 + 20].copy_from_slice(&base24.to_le_bytes());
    rom[d0 + 20..d0 + 24].copy_from_slice(&scale24.to_le_bytes());
    rom[d0 + 24..d0 + 28].copy_from_slice(&(0x33u32 | (0x0000_0500u32)).to_le_bytes()); // func=0x33, hiOffset=5

    // Slot 1: SLEEP PWM device (raw_op = 1 -> op_type = 2, source = THERM_VID_PWM_0_SLEEP 0x0e).
    let d1 = dt + 4 + 32;
    rom[d1] = 0x02;
    rom[d1 + 1] = 0x00;
    rom[d1 + 2..d1 + 4].copy_from_slice(&64u16.to_le_bytes());
    rom[d1 + 4..d1 + 8].copy_from_slice(&675_000u32.to_le_bytes());
    rom[d1 + 8..d1 + 12].copy_from_slice(&(500_000u32 | (1u32 << 24)).to_le_bytes());
    rom[d1 + 12..d1 + 16].copy_from_slice(&1_037_500u32.to_le_bytes());
    rom[d1 + 16..d1 + 20].copy_from_slice(&base24.to_le_bytes());
    rom[d1 + 20..d1 + 24].copy_from_slice(&scale24.to_le_bytes());
    rom[d1 + 24..d1 + 28].copy_from_slice(&0xffu32.to_le_bytes());

    // VOLT_POLICY v1x at physical 0x800: ver=0x10, hs=5, es=9, n=1, perfCoreVFSeqPolicyIdx=0.
    let pt = (pol_ptr + expansion) as usize;
    rom[pt..pt + 5].copy_from_slice(&[0x10, 5, 9, 1, 0]);
    let p0 = pt + 5;
    rom[p0] = pmu_volt::VOLT_POLICY_TYPE_SINGLE_RAIL;
    rom[p0 + 1..p0 + 5].copy_from_slice(&0u32.to_le_bytes()); // railIdx = 0

    (rom, base, expansion)
}

#[test]
fn emits_gv100_volt_groups_vfe_load_and_pmgr_gpio_init_cfg_from_extended_rom() {
    let (rom, base, expansion) = synthetic_gv100_volt_rom(300_000, 1_000_000, 668_750);
    let vb = Vbios::new(&rom, 0, base, expansion).expect("BIT P parsed");

    // VFE_LOAD RPC (`_nv050805rm`).
    let vfe = build_vfe_load_rpc(true);
    assert_eq!(vfe.len(), 0x14);
    assert_eq!(vfe[1], UNIT_PERF);
    assert_eq!(vfe[2], FUNC_VFE_LOAD);
    assert_eq!(vfe[0x10], 1);

    // DCB GPIO lookup & PMGR_GPIO_INIT_CFG (`_nv030067rm` / `_nv030071rm`).
    assert_eq!(dcb_gpio_lookup_pin(&vb, 0x33), 7);
    assert_eq!(dcb_gpio_lookup_pin(&vb, 0xff), 0xff);
    let mut gpio_rpc = [0u8; pmu_pmgr::RPC_SIZE_PMGR_GPIO_INIT_CFG];
    assert!(build_pmgr_gpio_init_cfg(&vb, &mut gpio_rpc));
    assert_eq!(gpio_rpc[1], pmu_pmgr::UNIT_PMGR);
    assert_eq!(gpio_rpc[2], pmu_pmgr::FUNC_PMGR_GPIO_INIT_CFG);
    assert_eq!(gpio_rpc[0x10], pmu_pmgr::GV100_GPIO_PIN_COUNT);
    // Pin 7 at 0x11 + 7*3 = 0x26: flags=0x0d, input_hw_enum=0x1f, output_hw_enum=0x5b.
    assert_eq!(&gpio_rpc[0x26..0x29], &[0x0d, 0x1f, 0x5b]);

    // VbiosVoltConfig.
    let cfg = parse_volt_config(&vb, 0x00a0).expect("volt config parsed");
    assert_eq!(cfg.volt_domain_hal, pmu_volt::VOLT_DOMAIN_HAL_SINGLE_RAIL);
    assert_eq!(cfg.logic_rail_idx, 0);
    assert_eq!(cfg.default_pwm_dev_idx, 0);
    assert_eq!(cfg.raw_period, 0x00a0);
    assert_eq!(cfg.volt_base_uv, 300_000);
    assert_eq!(cfg.volt_offset_scale_uv, 1_000_000);
    assert_eq!(cfg.volt_min_uv, 500_000);
    assert_eq!(cfg.volt_max_uv, 1_037_500);
    assert_eq!(cfg.boot_uv, 668_750);

    // VOLT_DEVICE emit.
    let mut dev_buf = vec![0u8; pmu_volt::SS_SIZE_VOLT_DEVICE_SET as usize];
    let dev_mask = emit_volt_device(&vb, 0x00a0, &mut |at, b| dev_buf[at as usize] = b).unwrap();
    assert_eq!(dev_mask, 0x03);
    assert_eq!(
        &dev_buf[0..4],
        &[0x01, 0xff, pmu_volt::CLASS_VOLT_DEVICE, 0x00]
    );
    let d0 = pmu_volt::VOLT_DEVICE_HDR_BYTES;
    assert_eq!(dev_buf[d0], pmu_volt::VOLT_DEVICE_TYPE_PWM);
    assert_eq!(
        u32::from_le_bytes(dev_buf[d0 + 0x08..d0 + 0x0c].try_into().unwrap()),
        128
    ); // switchDelayus (`_nv060681rm` +0x08)
    assert_eq!(
        u32::from_le_bytes(dev_buf[d0 + 0x0c..d0 + 0x10].try_into().unwrap()),
        500_000
    ); // min_uv (`_nv060681rm` +0x0c)
    assert_eq!(
        u32::from_le_bytes(dev_buf[d0 + 0x10..d0 + 0x14].try_into().unwrap()),
        1_037_500
    ); // max_uv (`_nv060681rm` +0x10)
    assert_eq!(
        u32::from_le_bytes(dev_buf[d0 + 0x14..d0 + 0x18].try_into().unwrap()),
        6_250
    ); // voltageStepuV = |scale| / raw_period (`_nv060681rm` +0x14)
    assert_eq!(
        u32::from_le_bytes(dev_buf[d0 + 0x1c..d0 + 0x20].try_into().unwrap()),
        0x00a0
    ); // rawPeriod (`_nv016578rm` +0x1c)
    assert_eq!(
        i32::from_le_bytes(dev_buf[d0 + 0x20..d0 + 0x24].try_into().unwrap()),
        300_000
    ); // voltageBaseuV (`_nv016578rm` +0x20)
    assert_eq!(
        i32::from_le_bytes(dev_buf[d0 + 0x24..d0 + 0x28].try_into().unwrap()),
        1_000_000
    ); // voltageOffsetScaleuV (`_nv016578rm` +0x24)
    assert_eq!(
        u32::from_le_bytes(dev_buf[d0 + 0x28..d0 + 0x2c].try_into().unwrap()),
        u32::from(pmu_volt::PWM_SOURCE_THERM_VID_PWM_0)
    ); // source (`_nv016578rm` +0x28)
    assert_eq!(dev_buf[d0 + 0x2c], 7); // gpioPin resolved from DCB GPIO func 0x33
    assert_eq!(
        u32::from_le_bytes(dev_buf[d0 + 0x30..d0 + 0x34].try_into().unwrap()),
        5
    ); // hiOffset
       // Slot 1 SLEEP PWM device uses THERM_VID_PWM_0_SLEEP (0x0e), never colliding with 0x04.
    let d1 = pmu_volt::VOLT_DEVICE_HDR_BYTES + pmu_volt::VOLT_DEVICE_ENTRY_BYTES;
    assert_eq!(
        u32::from_le_bytes(dev_buf[d1 + 0x08..d1 + 0x0c].try_into().unwrap()),
        64
    );
    assert_eq!(
        u32::from_le_bytes(dev_buf[d1 + 0x28..d1 + 0x2c].try_into().unwrap()),
        u32::from(pmu_volt::PWM_SOURCE_THERM_VID_PWM_0_SLEEP)
    );

    // VOLT_RAIL emit with SLEEP device cross-linked (`slot 1`).
    let mut rail_buf = vec![0u8; pmu_volt::SS_SIZE_VOLT_RAIL_SET as usize];
    let rail_mask = emit_volt_rail(&vb, dev_mask, &mut |at, b| rail_buf[at as usize] = b).unwrap();
    assert_eq!(rail_mask, 0x01);
    assert_eq!(
        &rail_buf[0..4],
        &[0x01, 0xff, pmu_volt::CLASS_VOLT_RAIL, 0x00]
    );
    assert_eq!(rail_buf[0x0c], pmu_volt::VOLT_DOMAIN_HAL_SINGLE_RAIL);
    let r0 = pmu_volt::VOLT_RAIL_HDR_BYTES;
    assert_eq!(rail_buf[r0], pmu_volt::VOLT_RAIL_TYPE_3X);
    assert_eq!(
        u16::from_le_bytes([rail_buf[r0 + 0x06], rail_buf[r0 + 0x07]]),
        3
    ); // relLimitVfeEquIdx (`_nv060754rm` +0x06)
    assert_eq!(
        u16::from_le_bytes([rail_buf[r0 + 0x08], rail_buf[r0 + 0x09]]),
        0xffff
    ); // altRelLimitVfeEquIdx (`_nv060754rm` +0x08)
    assert_eq!(
        u16::from_le_bytes([rail_buf[r0 + 0x0a], rail_buf[r0 + 0x0b]]),
        4
    ); // ovLimitVfeEquIdx (`_nv060754rm` +0x0a)
    assert_eq!(rail_buf[r0 + 0x10], 0); // leakagePwrEquIdx (`_nv060754rm` +0x10)
    assert_eq!(rail_buf[r0 + 0x11], 0); // voltDevIdxDefault (`_nv016645rm` -> `_nv060754rm` +0x11)
    assert_eq!(rail_buf[r0 + 0x12], 0xff); // voltDevIdxIpcVmin (`_nv016645rm` -> `_nv060754rm` +0x12)
    assert_eq!(rail_buf[r0 + 0x13], 0xff); // dynamicPwrEquIdx (`_nv060754rm` +0x13)
    assert_eq!(
        u32::from_le_bytes(rail_buf[r0 + 0x14..r0 + 0x18].try_into().unwrap()),
        1
    ); // clkDomainsProgMask (`_nv060754rm` +0x14)
    assert_eq!(
        u32::from_le_bytes(rail_buf[r0 + 0x18..r0 + 0x1c].try_into().unwrap()),
        3
    ); // voltDevMask (`_nv016645rm`: slot 0 DEFAULT + slot 1 SLEEP -> 0x3)
    assert_eq!(
        u32::from_le_bytes(rail_buf[r0 + 0x1c..r0 + 0x20].try_into().unwrap()),
        0
    ); // voltDevMaskSleep (`_nv060754rm` +0x1c)
    assert_eq!(
        u32::from_le_bytes(rail_buf[r0 + 0x38..r0 + 0x3c].try_into().unwrap()),
        668_750
    ); // vbiosBootVoltageuV (`_nv060754rm` +0x38)
    assert_eq!(rail_buf[r0 + 0x3c], 0xff); // baVminVoltDevIdx (`_nv060754rm` +0x3c)
    assert_eq!(rail_buf[r0 + 0x3d], pmu_volt::VOLT_DOMAIN_LOGIC);
    assert_eq!(rail_buf[r0 + 0x44], 1); // adcDevMask (`_nv060756rm` +0x44)
    assert_eq!(
        u16::from_le_bytes([rail_buf[r0 + 0x46], rail_buf[r0 + 0x47]]),
        6
    );
    assert_eq!(
        u16::from_le_bytes([rail_buf[r0 + 0x48], rail_buf[r0 + 0x49]]),
        0xffff
    );

    // VOLT_POLICY emit.
    let mut pol_buf = vec![0u8; pmu_volt::SS_SIZE_VOLT_POLICY_SET as usize];
    let pol_mask = emit_volt_policy(&vb, rail_mask, &mut |at, b| pol_buf[at as usize] = b).unwrap();
    assert_eq!(pol_mask, 0x01);
    assert_eq!(
        &pol_buf[0..4],
        &[0x01, 0xff, pmu_volt::CLASS_VOLT_POLICY, 0x00]
    );
    let p0 = pmu_volt::VOLT_POLICY_HDR_BYTES;
    assert_eq!(pol_buf[p0], pmu_volt::VOLT_POLICY_TYPE_SINGLE_RAIL);
    assert_eq!(pol_buf[p0 + 0x06], 0);

    // Negative-slope PWM board round-trips cleanly.
    let (neg_rom, nb, ne) = synthetic_gv100_volt_rom(1_300_000, -1_000_000, 687_500);
    let nvb = Vbios::new(&neg_rom, 0, nb, ne).unwrap();
    let ncfg = parse_volt_config(&nvb, 0x00a0).unwrap();
    assert_eq!(ncfg.volt_base_uv, 1_300_000);
    assert_eq!(ncfg.volt_offset_scale_uv, -1_000_000);
}

#[test]
fn volt_emitters_guard_ba_vmin_pins_over_32_v1x_rails_and_policy_edges() {
    // 1) Dangling baVminVoltDevIdx (slot 5, unemitted) is masked to 0xff; GPIO pins >= 32
    //    never push pin_count past GV100_GPIO_PIN_COUNT (32); multi-entry pin merges cleanly.
    let (mut rom, base, expansion) = synthetic_gv100_volt_rom(300_000, 1_000_000, 668_750);
    // Add 3 GPIO entries: pin 7 output, pin 7 input (same pin), pin 40 (>= 32, ignored).
    rom[0x180..0x186].copy_from_slice(&[0x41, 6, 3, 6, 0, 0]);
    rom[0x186..0x18a].copy_from_slice(&(7u32 | (0x33 << 8) | (0x5b << 16)).to_le_bytes());
    rom[0x18a..0x18c].copy_from_slice(&0x00d0u16.to_le_bytes());
    rom[0x18c..0x190].copy_from_slice(&(7u32 | (0x34 << 8) | (0x1f << 24)).to_le_bytes());
    rom[0x190..0x192].copy_from_slice(&0x00d0u16.to_le_bytes());
    rom[0x192..0x196].copy_from_slice(&(40u32 | (0x35 << 8) | (0x01 << 16)).to_le_bytes());
    rom[0x196..0x198].copy_from_slice(&0x00d0u16.to_le_bytes());
    // Set dangling baVminVoltDevIdx = 5 on rail 0.
    let re = 0x0680 + 5;
    rom[re + 0x14] = 5;

    let vb = Vbios::new(&rom, 0, base, expansion).unwrap();
    let mut gpio_rpc = [0u8; pmu_pmgr::RPC_SIZE_PMGR_GPIO_INIT_CFG];
    assert!(build_pmgr_gpio_init_cfg(&vb, &mut gpio_rpc));
    assert_eq!(gpio_rpc[0x10], pmu_pmgr::GV100_GPIO_PIN_COUNT);
    assert_eq!(&gpio_rpc[0x26..0x29], &[0x0d, 0x1f, 0x5b]); // merged both entries on pin 7

    let mut rail_buf = vec![0u8; pmu_volt::SS_SIZE_VOLT_RAIL_SET as usize];
    let rail_mask = emit_volt_rail(&vb, 0x03, &mut |at, b| rail_buf[at as usize] = b).unwrap();
    assert_eq!(rail_buf[pmu_volt::VOLT_RAIL_HDR_BYTES + 0x3c], 0xff);

    // 2) VOLT_POLICY referencing an unemitted rail or invalid perfCoreVFSeqPolicyIdx fails closed.
    assert!(emit_volt_policy(&vb, 0x02, &mut |_, _| {}).is_none());
    let mut bad_perf = rom.clone();
    bad_perf[0x0800 + 4] = 3; // perfCoreVFSeqPolicyIdx = 3, only slot 0 emitted
    let vb_bad_perf = Vbios::new(&bad_perf, 0, base, expansion).unwrap();
    assert!(emit_volt_policy(&vb_bad_perf, rail_mask, &mut |_, _| {}).is_none());

    // 3) VOLT_POLICY v1x SINGLE_RAIL_MULTI_STEP (0x04) serializes interSwitchDelay/ramp_up/ramp_down
    //    at +0x08/+0x0c/+0x10 (`_nv016627rm`).
    let mut ms_rom = rom.clone();
    let pt = 0x0800;
    ms_rom[pt..pt + 5].copy_from_slice(&[0x10, 5, 17, 1, 0]);
    ms_rom[pt + 5] = pmu_volt::VOLT_POLICY_TYPE_SINGLE_RAIL_MULTI_STEP;
    ms_rom[pt + 6..pt + 10].copy_from_slice(&0u32.to_le_bytes()); // rail 0
    ms_rom[pt + 10..pt + 14].copy_from_slice(&100u32.to_le_bytes()); // interSwitchDelayus
    ms_rom[pt + 14..pt + 18].copy_from_slice(&25_000u32.to_le_bytes()); // rampUpStepSizeuV
    ms_rom[pt + 18..pt + 22].copy_from_slice(&12_500u32.to_le_bytes()); // rampDownStepSizeuV
    let vb_ms = Vbios::new(&ms_rom, 0, base, expansion).unwrap();
    let mut pol_buf = vec![0u8; pmu_volt::SS_SIZE_VOLT_POLICY_SET as usize];
    assert_eq!(
        emit_volt_policy(&vb_ms, rail_mask, &mut |at, b| pol_buf[at as usize] = b),
        Some(1)
    );
    let p0 = pmu_volt::VOLT_POLICY_HDR_BYTES;
    assert_eq!(pol_buf[p0 + 0x06], 0);
    assert_eq!(
        u16::from_le_bytes([pol_buf[p0 + 0x08], pol_buf[p0 + 0x09]]),
        100
    );
    assert_eq!(
        u32::from_le_bytes(pol_buf[p0 + 0x0c..p0 + 0x10].try_into().unwrap()),
        25_000
    );
    assert_eq!(
        u32::from_le_bytes(pol_buf[p0 + 0x10..p0 + 0x14].try_into().unwrap()),
        12_500
    );

    // 4) Unsupported VOLT_RAIL version (0x30) or short v1x entry (< 13) is cleanly rejected,
    //    while real Quadro GV100 VOLT_RAIL v1x (`0x10`, `es=13`, `_nv000915rm`) parses & emits.
    let mut bad_rail = rom.clone();
    bad_rail[0x0680] = 0x30;
    let vb_bad = Vbios::new(&bad_rail, 0, base, expansion).unwrap();
    assert!(parse_volt_config(&vb_bad, 0x00a0).is_none());
    assert!(emit_volt_rail(&vb_bad, 0x03, &mut |_, _| {}).is_none());

    let mut v1_rail = rom.clone();
    // Exact Quadro GV100 (`88.00.5A.00.03`) VOLT_RAIL v1x (`hs=5, es=13, ec=1, hal=0`)
    // and entry[0] (`800 mV` boot, rel=0, alt=0xff, ov=2, dftDev=0, vmin=1, margin=3, bootVfe=0xff, dyn=1, leak=0xff).
    v1_rail[0x0680..0x0685].copy_from_slice(&[0x10, 5, 13, 1, 0]);
    v1_rail[0x0685..0x0685 + 13].copy_from_slice(&[
        0x00, 0x35, 0x0c, 0x00, 0x00, 0xff, 0x02, 0x00, 0x01, 0x03, 0xff, 0x01, 0xff,
    ]);
    let vb_v1 = Vbios::new(&v1_rail, 0, base, expansion).unwrap();
    let cfg_v1 = parse_volt_config(&vb_v1, 0x00a0).expect("Quadro GV100 VOLT_RAIL v1x parses");
    assert_eq!(cfg_v1.boot_uv, 800_000);
    assert_eq!(cfg_v1.default_pwm_dev_idx, 0);
    let mut rbuf_v1 = vec![0u8; pmu_volt::SS_SIZE_VOLT_RAIL_SET as usize];
    let rmask_v1 = emit_volt_rail(&vb_v1, 0x01, &mut |at, b| rbuf_v1[at as usize] = b)
        .expect("Quadro GV100 VOLT_RAIL v1x emits");
    assert_eq!(rmask_v1, 0x01);
    let r0 = pmu_volt::VOLT_RAIL_HDR_BYTES;
    assert_eq!(rbuf_v1[r0], pmu_volt::VOLT_RAIL_TYPE_3X);
    assert_eq!(
        u16::from_le_bytes([rbuf_v1[r0 + 0x06], rbuf_v1[r0 + 0x07]]),
        0
    ); // relLimitVfeEquIdx from v1x +0x04
    assert_eq!(
        u16::from_le_bytes([rbuf_v1[r0 + 0x0a], rbuf_v1[r0 + 0x0b]]),
        2
    ); // ovLimitVfeEquIdx from v1x +0x06
    assert_eq!(
        u16::from_le_bytes([rbuf_v1[r0 + 0x0c], rbuf_v1[r0 + 0x0d]]),
        3
    ); // voltMarginLimitVfeEquIdx from v1x +0x09
    assert_eq!(rbuf_v1[r0 + 0x10], 0); // leakagePwrEquIdx from v1x +0x07
    assert_eq!(rbuf_v1[r0 + 0x11], 0); // voltDevIdxDefault (`_nv016645rm`)
    assert_eq!(rbuf_v1[r0 + 0x12], 0xff); // voltDevIdxIpcVmin
    assert_eq!(rbuf_v1[r0 + 0x13], 1); // dynamicPwrEquIdx from v1x +0x0b
    assert_eq!(
        u32::from_le_bytes(rbuf_v1[r0 + 0x14..r0 + 0x18].try_into().unwrap()),
        0
    ); // clkDomainsProgMask (0 for v1x es=13)
    assert_eq!(
        u32::from_le_bytes(rbuf_v1[r0 + 0x18..r0 + 0x1c].try_into().unwrap()),
        1
    ); // voltDevMask (`_nv016645rm`: slot 0 DEFAULT)
    assert_eq!(
        u32::from_le_bytes(rbuf_v1[r0 + 0x38..r0 + 0x3c].try_into().unwrap()),
        800_000
    ); // vbiosBootVoltageuV
    assert_eq!(rbuf_v1[r0 + 0x3d], pmu_volt::VOLT_DOMAIN_LOGIC);

    // 5) Out-of-range raw_op (> 3) in VOLT_DEVICE is rejected cleanly.
    let mut bad_op = rom.clone();
    bad_op[0x0700 + 4 + 8..0x0700 + 4 + 12]
        .copy_from_slice(&(500_000u32 | (0xffu32 << 24)).to_le_bytes());
    let vb_bad_op = Vbios::new(&bad_op, 0, base, expansion).unwrap();
    assert!(parse_volt_config(&vb_bad_op, 0x00a0).is_none());
}

#[test]
fn quadro_gv100_pwr_policy_v3x_emits_all_subclasses_rels_and_violations() {
    // Verifies exact R580 `_nv013039rm`/`_nv053499rm`/`_nv053539rm`/`_nv015717rm`/`_nv015866rm`
    // serialization on Quadro GV100's 5-subclass PWR_POLICY v3x table (TOTAL_GPU, PROP_LIMIT
    // with limitRated < limitMax, HW_THRESHOLD in mA, BALANCE, WORKLOAD_SINGLE_1X with bDynamic=1,
    // embedded WEIGHT + BALANCE relationships with DCB GPIO 0x7e -> PMGR_PWM, and PROPGAIN violation).
    let mut rom = vec![0u8; 0x2000];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    // DCB 4.1 at 0x200 -> GPIO table at 0x240 with func=0x7e -> pin 26, outHwEnum=0x5e (THERM_PWM,
    // source 3 @ UTILSCLK 108 MHz -> period 4320 at 25 kHz, distinct from the source-2 fallback).
    rom[0x36..0x38].copy_from_slice(&0x200u16.to_le_bytes());
    rom[0x200] = 0x41;
    rom[0x201] = 0x29;
    rom[0x200 + 6..0x200 + 10].copy_from_slice(&0x4edc_bdcbu32.to_le_bytes());
    rom[0x200 + 0x0a..0x200 + 0x0c].copy_from_slice(&0x240u16.to_le_bytes());
    rom[0x240..0x246].copy_from_slice(&[0x41, 6, 1, 5, 0, 0]);
    let w0_bal: u32 = 26 | (0x7e << 8) | (0x5e << 16);
    rom[0x246..0x24a].copy_from_slice(&w0_bal.to_le_bytes());

    // BIT 'P' +0x2c -> 0x400 (hs=39, es=54, n=16, rel_es=10, rel_n=4, viol_es=13, viol_n=1).
    let t = 0x400usize;
    rom[0x40 + 0x2c..0x40 + 0x30].copy_from_slice(&(t as u32).to_le_bytes());
    let hdr: [u8; 39] = [
        0x30, 39, 54, 16, 0x14, 0x00, 0x14, 0x00, 10, 4, 0x02, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x32, 0x0f, 0x0e, 0xff, 13, 1, 0xff, 0, 0xff,
    ];
    rom[t..t + 39].copy_from_slice(&hdr);

    let write_pol = |buf: &mut [u8],
                     idx: usize,
                     b0: u8,
                     ch: u8,
                     d0: u32,
                     d1: u32,
                     d2: u32,
                     p0: u32,
                     p1: u32,
                     p2: u32,
                     b34: u8| {
        let v = t + 39 + idx * 54;
        buf[v] = b0;
        buf[v + 1] = ch;
        buf[v + 2..v + 6].copy_from_slice(&d0.to_le_bytes());
        buf[v + 6..v + 10].copy_from_slice(&d1.to_le_bytes());
        buf[v + 10..v + 14].copy_from_slice(&d2.to_le_bytes());
        buf[v + 14..v + 18].copy_from_slice(&p0.to_le_bytes());
        buf[v + 18..v + 22].copy_from_slice(&p1.to_le_bytes());
        buf[v + 22..v + 26].copy_from_slice(&p2.to_le_bytes());
        buf[v + 34] = b34;
        buf[v + 41] = 1;
    };
    write_pol(
        &mut rom,
        0,
        0x0a,
        1,
        1,
        5_001_000,
        5_001_000,
        0x1000_0800,
        0xff00_0001,
        0xffff,
        0,
    );
    write_pol(
        &mut rom,
        1,
        0x04,
        7,
        1,
        1_001_000,
        1_001_000,
        0x0001_0000,
        0,
        0,
        0,
    );
    write_pol(
        &mut rom,
        2,
        0x01,
        0,
        100_000,
        250_000,
        250_000,
        0x0000_0001,
        0,
        0,
        0x02,
    );
    rom[t + 39 + 2 * 54 + 35..t + 39 + 2 * 54 + 41]
        .copy_from_slice(&[0x2b, 0x07, 0x00, 0x0c, 0x80, 0x10]);
    write_pol(&mut rom, 3, 0x04, 3, 1_000, 66_000, 78_000, 0, 0, 0, 0);
    write_pol(&mut rom, 4, 0x04, 6, 1_000, 175_000, 175_000, 0, 0, 0, 0);
    write_pol(&mut rom, 7, 0x15, 8, 696, 39_304, 39_304, 0, 0, 0, 0);
    write_pol(&mut rom, 8, 0x15, 9, 696, 39_304, 39_304, 0, 0, 0, 0);
    write_pol(&mut rom, 9, 0x15, 10, 10_000, 18_000, 20_000, 0, 0, 0, 0);
    write_pol(&mut rom, 11, 0x08, 0, 0, 0, 0, 0x0303, 0, 0, 0);
    write_pol(
        &mut rom,
        14,
        0x2a,
        1,
        1,
        5_001_000,
        5_001_000,
        0x1000_0800,
        0x0000_0001,
        0xffff,
        0,
    );
    write_pol(
        &mut rom,
        15,
        0x0a,
        1,
        1,
        5_001_000,
        5_001_000,
        0x1000_0800,
        0xff00_0001,
        0xffff,
        1,
    );

    // Embedded relationships at t + 39 + 16*54.
    let rel_base = t + 39 + 16 * 54;
    rom[rel_base..rel_base + 10].copy_from_slice(&[0x01, 0x00, 0x00, 0x10, 0, 0, 0, 0, 0, 0]);
    rom[rel_base + 10..rel_base + 20].copy_from_slice(&[0x01, 0x01, 0x00, 0x10, 0, 0, 0, 0, 0, 0]);
    rom[rel_base + 30..rel_base + 40]
        .copy_from_slice(&[0x02, 0x03, 0x04, 0x7e, 0x32, 0x03, 0xa8, 0x61, 0x00, 0xff]);

    // Embedded violation at rel_base + 4*10.
    let viol_base = rel_base + 4 * 10;
    rom[viol_base..viol_base + 13].copy_from_slice(&[
        0x01, 0x01, 0x01, 0x00, 0x08, 0x00, 0x80, 0x1a, 0x06, 0, 0, 0, 0,
    ]);

    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let mut buf = vec![0u8; GROUPS[8].region as usize];
    emit(&vb, 8, &mut |at, b| buf[at as usize] = b).expect("Quadro GV100 PWR_POLICY emits");

    let u32_at = |off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
    let u16_at = |off: usize| u16::from_le_bytes([buf[off], buf[off + 1]]);
    assert_eq!(u16_at(4), 16);
    assert_eq!(u32_at(8), 0x0000_cb9f);
    assert_eq!(buf[0x12], 2);
    assert_eq!(buf[0x15], 15);
    assert_eq!(buf[0x16], 14);
    assert_eq!(u32_at(0x28), 0x0000_c001);
    assert_eq!(u32_at(0x2c), 0x0000_0001);
    assert_eq!(u32_at(0x30), 0x0000_c000);
    assert_eq!(u32_at(0x34), 0x0000_039e);
    assert_eq!(u32_at(0x38), 0x0000_0800);

    // pol[0]: numLimitInputs = 5 (self + pol[2] + pol[1,3,4]).
    let e0 = 0xa0;
    assert_eq!(u32_at(e0), 0x0b);
    assert_eq!(buf[e0 + 5], 5);
    // pol[2] TOTAL_GPU: integral copied, staticRelIdx = 0xffff, rmin/rmax = 0x1000.
    let e2 = 0xa0 + 2 * 0x1e0;
    assert_eq!(u32_at(e2), 0x00);
    assert_eq!(buf[e2 + 5], 1);
    assert_eq!(
        &buf[e2 + 0xb4..e2 + 0xba],
        &[0x2b, 0x07, 0x00, 0x0c, 0x80, 0x10]
    );
    assert_eq!(buf[e2 + 0xf1], 1);
    assert_eq!(buf[e2 + 0xf2], 0);
    assert_eq!(u16_at(e2 + 0x110), 0xffff);
    assert_eq!(u16_at(e2 + 0x116), 0x1000);
    assert_eq!(u32_at(e2 + 0x138), 0x1000);
    assert_eq!(u32_at(e2 + 0x184), 0x1000);
    // pol[3] PROP_LIMIT: verify +0x08=min(1000), +0x0c=max(78000), +0x10=rated(66000), arb=66000.
    let e3 = 0xa0 + 3 * 0x1e0;
    assert_eq!(u32_at(e3 + 0x08), 1_000);
    assert_eq!(u32_at(e3 + 0x0c), 78_000);
    assert_eq!(u32_at(e3 + 0x10), 66_000);
    assert_eq!(u32_at(e3 + 0x20), 66_000);
    assert_eq!(u32_at(e3 + 0x24), 66_000);
    assert_eq!(u32_at(e3 + 0x2c), 66_000);
    // pol[7] HW_THRESHOLD: limitUnit = 1 (mA), pcieIdx = 0xff.
    let e7 = 0xa0 + 7 * 0x1e0;
    assert_eq!(u32_at(e7), 0x04);
    assert_eq!(buf[e7 + 6], 1);
    assert_eq!(buf[e7 + 0xcf], 0xff);
    // pol[14] WORKLOAD_SINGLE_1X: bDynamic = 1, +0xd2 = 0xff (not v[21]=0).
    let e14 = 0xa0 + 14 * 0x1e0;
    assert_eq!(u32_at(e14), 0x0b);
    assert_eq!(buf[e14 + 0xc8], 1);
    assert_eq!(buf[e14 + 0xd2], 0xff);

    // Sub-group 1 (`0x3ca0`): rel_slots = 4, rel_mask = 0x0b, rel[3] BALANCE.
    let sub = 0x3ca0usize;
    assert_eq!(u16_at(sub + 4), 4);
    assert_eq!(u32_at(sub + 8), 0x0b);
    let r3 = sub + 0x10 + 3 * 0x30;
    assert_eq!(buf[r3], 0x01);
    assert_eq!(buf[r3 + 4], 0x03);
    assert_eq!(u32_at(r3 + 0x08), 4_320); // UTILSCLK 108 MHz / 25 kHz
    assert_eq!(u32_at(r3 + 0x0c), 0x8000); // 50%
    assert_eq!(u32_at(r3 + 0x10), 0x07ae); // 3%
    assert_eq!(u32_at(r3 + 0x14), 3); // THERM_PWM
    assert_eq!(buf[r3 + 0x18], 4);
    assert_eq!(buf[r3 + 0x19], 0xff);
    assert_eq!(buf[r3 + 0x1b], 1);

    // Sub-group 2 (`0x42b0`): viol_slots = 1, viol_mask = 0x01, viol[0] PROPGAIN.
    let sub2 = 0x42b0usize;
    assert_eq!(u16_at(sub2 + 4), 1);
    assert_eq!(u32_at(sub2 + 8), 0x01);
    let v0 = sub2 + 0x10;
    assert_eq!(buf[v0], 0x00);
    assert_eq!(buf[v0 + 6], 1);
    assert_eq!(buf[v0 + 7], 1);
    assert_eq!(u16_at(v0 + 8), 0x0800);
    assert_eq!(u32_at(v0 + 0x0c), 0x061a_8000);

    // TOTAL_GPU static relationship validation on the Quadro fixture (`emitted_rel_mask = 0x0b`,
    // slots 0, 1, 3 emitted; slot 31 absent):
    // - Enabling static control (`b0 = 0x21` or `bDyn = 1`) with an absent slot 31 in either
    //   static slot rejects the group cleanly.
    let p2_off = t + 39 + 2 * 54;
    let orig_b0 = rom[p2_off];
    let orig_p0 = u32::from_le_bytes(rom[p2_off + 14..p2_off + 18].try_into().unwrap());
    let orig_p2 = u32::from_le_bytes(rom[p2_off + 22..p2_off + 26].try_into().unwrap());

    // Inactive (`b0 = 0x01`, `bDyn = 0`) ignores static bytes and preserves `0xffff`/`0xffff`.
    rom[p2_off + 14..p2_off + 18].copy_from_slice(&0x1f1f_0001u32.to_le_bytes());
    let vb_inactive = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    buf.fill(0);
    emit(&vb_inactive, 8, &mut |at, b| buf[at as usize] = b)
        .expect("disabled TOTAL_GPU static indices must remain ignored");
    assert_eq!(
        u16::from_le_bytes([buf[e2 + 0x110], buf[e2 + 0x111]]),
        0xffff
    );
    assert_eq!(
        u16::from_le_bytes([buf[e2 + 0x112], buf[e2 + 0x113]]),
        0xffff
    );

    // Enabled via `bEnable` (`b0 = 0x21`) with slot 31 in rel0 or rel1 -> rejected.
    rom[p2_off] = 0x21;
    for bad_p0 in [0x031f_0001u32, 0x1f03_0001u32] {
        rom[p2_off + 14..p2_off + 18].copy_from_slice(&bad_p0.to_le_bytes());
        let vb_bad = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
        assert!(
            emit(&vb_bad, 8, &mut |at, b| buf[at as usize] = b).is_none(),
            "enabled TOTAL_GPU static p0={bad_p0:#010x} pointing to absent slot 31 must fail"
        );
    }

    // Enabled via `bDyn` (`p2 bit 11`) with absent slot 31 -> also rejected.
    rom[p2_off] = orig_b0;
    rom[p2_off + 14..p2_off + 18].copy_from_slice(&0x031f_0001u32.to_le_bytes());
    rom[p2_off + 22..p2_off + 26].copy_from_slice(&(orig_p2 | (1u32 << 11)).to_le_bytes());
    let vb_bad_dyn = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_bad_dyn, 8, &mut |at, b| buf[at as usize] = b).is_none());

    // Enabled with valid emitted slots (1, 3) and optional unused `0xff` -> accepted.
    rom[p2_off] = 0x21;
    rom[p2_off + 22..p2_off + 26].copy_from_slice(&orig_p2.to_le_bytes());
    rom[p2_off + 14..p2_off + 18].copy_from_slice(&0x0301_0001u32.to_le_bytes());
    let vb_ok_static = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    buf.fill(0);
    emit(&vb_ok_static, 8, &mut |at, b| buf[at as usize] = b)
        .expect("enabled TOTAL_GPU with emitted static slots must succeed");
    assert_eq!(u16::from_le_bytes([buf[e2 + 0x110], buf[e2 + 0x111]]), 1);
    assert_eq!(u16::from_le_bytes([buf[e2 + 0x112], buf[e2 + 0x113]]), 3);

    rom[p2_off + 14..p2_off + 18].copy_from_slice(&0xff03_0001u32.to_le_bytes());
    let vb_opt_unused = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    buf.fill(0);
    emit(&vb_opt_unused, 8, &mut |at, b| buf[at as usize] = b)
        .expect("enabled TOTAL_GPU with optional 0xff static slot must succeed");
    assert_eq!(u16::from_le_bytes([buf[e2 + 0x110], buf[e2 + 0x111]]), 3);
    assert_eq!(
        u16::from_le_bytes([buf[e2 + 0x112], buf[e2 + 0x113]]),
        0x00ff
    );
    rom[p2_off] = orig_b0;
    rom[p2_off + 14..p2_off + 18].copy_from_slice(&orig_p0.to_le_bytes());
}

#[test]
fn therm_channel0_gpu_provider_parses_bit_p_slot_48_and_falls_back_to_zero() {
    let mut rom = vec![0u8; 0x300];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x60, 0, 0x40, 0]);
    let vb_empty = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(therm_channel0_gpu_provider(&vb_empty), 0);

    rom[0x40 + 0x48..0x40 + 0x4c].copy_from_slice(&0x180u32.to_le_bytes());
    rom[0x180..0x189].copy_from_slice(&[0x10, 9, 5, 2, 0, 1, 0xff, 0x1c, 0xff]);
    rom[0x189..0x18e].copy_from_slice(&[0x01, 0x00, 0x05, 0x00, 0xc1]);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(therm_channel0_gpu_provider(&vb), 5);

    // Out-of-range provider falls back to 0 (TSENSE).
    rom[0x18b] = 12;
    let vb_bad = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(therm_channel0_gpu_provider(&vb_bad), 0);
}

#[test]
fn volt_and_pwr_policy_parser_edge_cases_handle_sentinels_malformed_slot0_and_short_v2x() {
    // 1) PWR_POLICY PROP_LIMIT with unused 0xff/0xff sentinel emits count 0 (not 1).
    let mut rom = vec![0u8; 0x1000];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x80, 0, 0x40, 0]);
    let pt = 0x200usize;
    rom[0x40 + 0x2c..0x40 + 0x30].copy_from_slice(&(pt as u32).to_le_bytes());
    let hdr: [u8; 39] = [
        0x30, 39, 54, 1, 0x14, 0, 0x14, 0, 10, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0x32, 0x0f, 0x0e, 0xff, 13, 0, 0xff, 0, 0xff,
    ];
    rom[pt..pt + 39].copy_from_slice(&hdr);
    let pe = pt + 39;
    rom[pe] = 0x04; // PROP_LIMIT
    rom[pe + 1] = 0; // chIdx
    rom[pe + 2..pe + 6].copy_from_slice(&1_000u32.to_le_bytes());
    rom[pe + 6..pe + 10].copy_from_slice(&100_000u32.to_le_bytes());
    rom[pe + 10..pe + 14].copy_from_slice(&100_000u32.to_le_bytes());
    rom[pe + 14..pe + 18].copy_from_slice(&0x0000_ffffu32.to_le_bytes()); // first=0xff, last=0xff
    rom[pe + 41] = 1;
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let mut pol_buf = vec![0u8; GROUPS[8].region as usize];
    emit(&vb, 8, &mut |at, b| pol_buf[at as usize] = b).expect("PROP_LIMIT emits");
    assert_eq!(pol_buf[0xa0 + 0xc8], 0xff);
    assert_eq!(pol_buf[0xa0 + 0xc9], 0);

    // 2) VOLT_DEVICE slot 0 malformed DEFAULT (min_uv == 0, invalid), slot 1 valid DEFAULT:
    //    `parse_volt_config` must skip slot 0 and pick slot 1, matching `emit_volt_device`.
    let (mut vrom, vbase, vexp) = synthetic_gv100_volt_rom(300_000, 1_000_000, 668_750);
    let dt = (0x0500u32 + vexp) as usize;
    let d0 = dt + 4;
    let d1 = dt + 4 + 32;
    // Make slot 0 malformed (`max_uv < min_uv`) and make slot 1 a valid DEFAULT (`raw_op = 0`).
    vrom[d0 + 8..d0 + 12].copy_from_slice(&900_000u32.to_le_bytes());
    vrom[d0 + 12..d0 + 16].copy_from_slice(&500_000u32.to_le_bytes()); // max < min -> rejected
    vrom[d1 + 8..d1 + 12].copy_from_slice(&500_000u32.to_le_bytes()); // raw_op = 0 -> DEFAULT
    let vvb = Vbios::new(&vrom, 0, vbase, vexp).unwrap();
    let cfg = parse_volt_config(&vvb, 0x00a0).expect("valid slot 1 must be chosen");
    assert_eq!(cfg.default_pwm_dev_idx, 1);

    // 3) VOLT_RAIL v2x with `es = 28` (`0x1c`, > `0x17..0x1b` but < 31): `vfe_u16` must read
    //    high bytes at `0x17..0x1b` (`es > hi_off`) instead of truncating to 8-bit `expand_vfe`.
    let (mut rrom, rbase, rexp) = synthetic_gv100_volt_rom(300_000, 1_000_000, 668_750);
    let rt = (0x0480u32 + rexp) as usize;
    rrom[rt + 2] = 28; // es = 28 (covers high bytes +0x17..+0x1b, omits +0x1c..+0x1e)
    let re = rt + 5;
    rrom[re + 0x04] = 0x12; // relLimit lo
    rrom[re + 0x17] = 0x01; // relLimit hi -> 0x0112 (at +0x24 in PMU rail entry)
    rrom[re + 0x06] = 0x34; // ovLimit lo
    rrom[re + 0x19] = 0x02; // ovLimit hi -> 0x0234 (at +0x28 in PMU rail entry)
    let rvb = Vbios::new(&rrom, 0, rbase, rexp).unwrap();
    let mut rbuf = vec![0u8; pmu_volt::SS_SIZE_VOLT_RAIL_SET as usize];
    let rmask = emit_volt_rail(&rvb, 0x01, &mut |at, b| rbuf[at as usize] = b).unwrap();
    assert_eq!(rmask, 0x01);
    let r0 = pmu_volt::VOLT_RAIL_HDR_BYTES;
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x06], rbuf[r0 + 0x07]]),
        0x0112
    );
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x0a], rbuf[r0 + 0x0b]]),
        0x0234
    );
    // adcVfeEquIdx0 hi byte (+0x1d) is past `es = 28`, so it falls back to 8-bit `expand_vfe`.
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x46], rbuf[r0 + 0x47]]),
        0x0006
    );
}

#[test]
fn volt_rail_v1x_accepts_es12_v100_pcie_and_es7_minimum() {
    // 1) Tesla V100-PCIE-16GB (`0c:00.0` / `0e:00.0`): VOLT_RAIL v1.0 with `es = 12` (`0x0c`).
    let (mut rom, base, exp) = synthetic_gv100_volt_rom(300_000, 1_000_000, 800_000);
    let rt = (0x0480u32 + exp) as usize;
    rom[rt..rt + 5].copy_from_slice(&[0x10, 5, 12, 1, 0]); // ver=0x10, hs=5, es=12, n=1, hal=0
    let re = rt + 5;
    rom[re..re + 12].copy_from_slice(&[
        0x00, 0x35, 0x0c, 0x00, // boot_uv = 800_000 uV
        0x00, // rel_limit = 0
        0xff, // alt_rel_limit = 0xffff
        0x02, // ov_limit = 2
        0x00, // leakage_pwr = 0
        0x01, // vmin_lim = 1
        0x03, // volt_margin = 3
        0xff, // boot_volt_vfe = 0xffff
        0x01, // dyn_pwr = 1
    ]);
    let vb = Vbios::new(&rom, 0, base, exp).unwrap();
    let cfg = parse_volt_config(&vb, 0x00a0).expect("V100-PCIE es=12 must parse");
    assert_eq!(cfg.boot_uv, 800_000);
    let mut rbuf = vec![0u8; pmu_volt::SS_SIZE_VOLT_RAIL_SET as usize];
    let rmask = emit_volt_rail(&vb, 0x01, &mut |at, b| rbuf[at as usize] = b).unwrap();
    assert_eq!(rmask, 0x01);
    let r0 = pmu_volt::VOLT_RAIL_HDR_BYTES;
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x06], rbuf[r0 + 0x07]]),
        0x0000
    ); // relLimit
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x08], rbuf[r0 + 0x09]]),
        0xffff
    ); // altRelLimit
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x0a], rbuf[r0 + 0x0b]]),
        0x0002
    ); // ovLimit
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x0c], rbuf[r0 + 0x0d]]),
        0x0003
    ); // voltMargin
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x0e], rbuf[r0 + 0x0f]]),
        0xffff
    ); // bootVoltVfe
    assert_eq!(rbuf[r0 + 0x10], 0x00); // leakagePwrEquIdx
    assert_eq!(rbuf[r0 + 0x13], 0x01); // dynamicPwrEquIdx

    // 2) Minimum `_nv000915rm` v1.x entry size (`es = 7`): optional fields +0x07..+0x0d default.
    rom[rt + 2] = 7;
    let vb7 = Vbios::new(&rom, 0, base, exp).unwrap();
    assert!(parse_volt_config(&vb7, 0x00a0).is_some());
    rbuf.fill(0);
    let rmask7 = emit_volt_rail(&vb7, 0x01, &mut |at, b| rbuf[at as usize] = b).unwrap();
    assert_eq!(rmask7, 0x01);
    assert_eq!(rbuf[r0 + 0x10], 0xff); // leakagePwrEquIdx defaulted
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x0c], rbuf[r0 + 0x0d]]),
        0xffff
    ); // voltMargin defaulted
    assert_eq!(
        u16::from_le_bytes([rbuf[r0 + 0x0e], rbuf[r0 + 0x0f]]),
        0xffff
    ); // bootVoltVfe defaulted
    assert_eq!(rbuf[r0 + 0x13], 0xff); // dynamicPwrEquIdx defaulted

    // 3) Below `_nv000915rm` minimum (`es = 6`) is still rejected.
    rom[rt + 2] = 6;
    let vb6 = Vbios::new(&rom, 0, base, exp).unwrap();
    assert!(parse_volt_config(&vb6, 0x00a0).is_none());

    // 4) Truncated `VOLT_RAIL` entry (`es = 13` where unread byte `+12` lies past ROM end) is
    //    rejected by both `parse_volt_config` and `emit_volt_rail` while `VOLT_DEVICE` stays valid.
    let end_rt = rom.len() - 17; // exact room for `hs (5) + es (12)`, 1 byte short of `es = 13`
    rom.copy_within(rt..rt + 17, end_rt);
    rom[end_rt + 2] = 12;
    let end_ptr = (end_rt as u32) - exp;
    rom[0x40 + 0x68..0x40 + 0x6c].copy_from_slice(&end_ptr.to_le_bytes());
    let vb_fit = Vbios::new(&rom, 0, base, exp).unwrap();
    assert!(parse_volt_config(&vb_fit, 0x00a0).is_some());
    assert!(emit_volt_rail(&vb_fit, 0x01, &mut |at, b| rbuf[at as usize] = b).is_some());
    rom[end_rt + 2] = 13;
    let vb_trunc = Vbios::new(&rom, 0, base, exp).unwrap();
    assert!(parse_volt_config(&vb_trunc, 0x00a0).is_none());
    assert!(emit_volt_rail(&vb_trunc, 0x01, &mut |at, b| rbuf[at as usize] = b).is_none());
}

#[test]
fn dcb_gpio_lookup_rejects_out_of_range_pins_and_truncated_tables() {
    let (mut rom, base, exp) = synthetic_gv100_volt_rom(300_000, 1_000_000, 800_000);
    // DCB 4.1 header lives at 0x100 and its GPIO table lives at 0x180 (hs=6, ecnt=2, esz=5).
    let gpio = 0x180usize;
    // Pin 7 (valid, < 32) for func 0x51, pin 40 (out of GV100 32-pin range) for func 0x52.
    rom[gpio..gpio + 6].copy_from_slice(&[0x41, 6, 2, 5, 0, 0]);
    let w0_pin7: u32 = 7 | (0x51 << 8);
    let w0_pin40: u32 = 40 | (0x52 << 8);
    rom[gpio + 6..gpio + 10].copy_from_slice(&w0_pin7.to_le_bytes());
    rom[gpio + 11..gpio + 15].copy_from_slice(&w0_pin40.to_le_bytes());
    let vb = Vbios::new(&rom, 0, base, exp).unwrap();
    assert_eq!(dcb_gpio_lookup_pin(&vb, 0x51), 7);
    assert_eq!(dcb_gpio_lookup_pin(&vb, 0x52), 0xff);

    // Truncated trailing record invalidates the entire DCB GPIO table: prefix match must not leak.
    let end_gpio = rom.len() - 12; // room for hs(6) + entry0(5) + 1 byte of entry1 (truncated)
    rom.copy_within(gpio..gpio + 12, end_gpio);
    let end_ptr = (end_gpio as u32) - exp;
    rom[0x100 + 0x0a..0x100 + 0x0c].copy_from_slice(&(end_ptr as u16).to_le_bytes());
    let vb_trunc = Vbios::new(&rom, 0, base, exp).unwrap();
    assert_eq!(dcb_gpio_lookup_pin(&vb_trunc, 0x51), 0xff);

    // Declared 7-byte DCB 4.1 record with only 6 bytes left in ROM must be rejected by both
    // lookup and PMGR GPIO init, while complete 6-byte records succeed.
    let end6 = rom.len() - 12; // hs(6) + 6 bytes remaining
    rom[end6..end6 + 6].copy_from_slice(&[0x41, 6, 1, 6, 0, 0]);
    rom[end6 + 6..end6 + 10].copy_from_slice(&w0_pin7.to_le_bytes());
    rom[end6 + 10..end6 + 12].copy_from_slice(&0x00d0u16.to_le_bytes());
    let ptr6 = (end6 as u32) - exp;
    rom[0x100 + 0x0a..0x100 + 0x0c].copy_from_slice(&(ptr6 as u16).to_le_bytes());
    let vb_ok6 = Vbios::new(&rom, 0, base, exp).unwrap();
    assert_eq!(dcb_gpio_lookup_pin(&vb_ok6, 0x51), 7);
    let mut gpio_rpc = [0u8; pmu_pmgr::RPC_SIZE_PMGR_GPIO_INIT_CFG];
    assert!(build_pmgr_gpio_init_cfg(&vb_ok6, &mut gpio_rpc));

    rom[end6 + 3] = 7; // esz=7 requires 13 bytes, only 12 remain
    let vb_trunc7 = Vbios::new(&rom, 0, base, exp).unwrap();
    assert_eq!(dcb_gpio_lookup_pin(&vb_trunc7, 0x51), 0xff);
    assert!(!build_pmgr_gpio_init_cfg(&vb_trunc7, &mut gpio_rpc));
}

#[test]
fn pwr_policy_prop_limit_uses_same_range_for_input_count_and_serialization() {
    let mut rom = vec![0u8; 0x1000];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    let t = 0x200usize;
    rom[0x40 + 0x2c..0x40 + 0x30].copy_from_slice(&(t as u32).to_le_bytes());
    // hs=39, es=54, n=3, rel_es=10, rel_n=1, viol_es=13, viol_n=0.
    let mut hdr = [0u8; 39];
    hdr[0] = 0x30;
    hdr[1] = 39;
    hdr[2] = 54;
    hdr[3] = 3;
    hdr[8] = 10;
    hdr[9] = 1;
    hdr[34] = 13;
    rom[t..t + 39].copy_from_slice(&hdr);

    // pol[0]: WORKLOAD_SINGLE_1X target of rel[0].
    let p0 = t + 39;
    rom[p0] = 0x0a;
    rom[p0 + 41] = 1;
    // pol[1]: PROP_LIMIT with first=0, last=0xff (invalid endpoint -> count 0, +0 inputs).
    let p1 = p0 + 54;
    rom[p1] = 0x04;
    rom[p1 + 14..p1 + 18].copy_from_slice(&0x0000_ff00u32.to_le_bytes());
    rom[p1 + 41] = 1;
    // pol[2]: PROP_LIMIT with first=0, last=0 (valid 1-element range -> count 1, +1 input).
    let p2 = p1 + 54;
    rom[p2] = 0x04;
    rom[p2 + 14..p2 + 18].copy_from_slice(&0x0000_0000u32.to_le_bytes());
    rom[p2 + 41] = 1;

    // rel[0]: WEIGHT targeting pol[0].
    let rel_base = t + 39 + 3 * 54;
    rom[rel_base..rel_base + 10].copy_from_slice(&[0x01, 0x00, 0x00, 0x10, 0, 0, 0, 0, 0, 0]);

    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let mut buf = vec![0u8; GROUPS[8].region as usize];
    emit(&vb, 8, &mut |at, b| buf[at as usize] = b).unwrap();
    // pol[0] numLimitInputs = 1 (self) + 1 (pol[2]) = 2, NOT 3 (pol[1] last=0xff ignored).
    assert_eq!(buf[0xa0 + 5], 2);
    assert_eq!(buf[0xa0 + 0x1e0 + 0xc9], 0); // pol[1] emitted count 0
    assert_eq!(buf[0xa0 + 2 * 0x1e0 + 0xc9], 1); // pol[2] emitted count 1

    // PROP_LIMIT range 0..=1 when only slot 0 exists (rel_n=1) must be rejected before upload.
    rom[p2 + 14..p2 + 18].copy_from_slice(&0x0000_0100u32.to_le_bytes()); // first=0, last=1
    let vb_missing = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_missing, 8, &mut |at, b| buf[at as usize] = b).is_none());

    // Same if rel_n=2 but slot 1 carries an unsupported nonzero relationship type (0x05).
    rom[t + 9] = 2;
    rom[rel_base + 10..rel_base + 20].copy_from_slice(&[0x05, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]);
    let vb_unsup = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_unsup, 8, &mut |at, b| buf[at as usize] = b).is_none());

    // 4-byte BALANCE relationship (`rel_es = 4`, `rty = 0x02`) is omitted by the emitter, so
    // referencing slot 0 from PROP_LIMIT, TOTAL_GPU, or BALANCE must be rejected consistently.
    rom[t + 8] = 4; // rel_es = 4
    rom[t + 9] = 1; // rel_n = 1
    rom[rel_base..rel_base + 4].copy_from_slice(&[0x02, 0x00, 0, 0]); // 4-byte BALANCE (omitted)
    rom[p2 + 14..p2 + 18].copy_from_slice(&0x0000_0000u32.to_le_bytes()); // PROP_LIMIT 0..=0
    let vb_bal4_prop = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_bal4_prop, 8, &mut |at, b| buf[at as usize] = b).is_none());

    // TOTAL_GPU referencing omitted 4-byte BALANCE at coreRelIdx = 0 is also rejected.
    rom[p2] = 0x01; // TOTAL_GPU
    rom[p2 + 14..p2 + 18].copy_from_slice(&0x0000_00ffu32.to_le_bytes()); // fbRel=0xff, coreRel=0
    let vb_bal4_tgp = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_bal4_tgp, 8, &mut |at, b| buf[at as usize] = b).is_none());

    // BALANCE policy referencing omitted 4-byte BALANCE at 0..=0 is also rejected.
    rom[p2] = 0x08; // BALANCE
    rom[p2 + 14..p2 + 18].copy_from_slice(&0x0000_0000u32.to_le_bytes()); // 0..=0
    let vb_bal4_pol = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_bal4_pol, 8, &mut |at, b| buf[at as usize] = b).is_none());

    // Single PROP_LIMIT at slot 0 referencing WEIGHT rel[0]: target policy slot 1 (missing)
    // must be rejected rather than counting/serializing a dangling target; target slot 0 passes.
    let mut single_rom = vec![0u8; 0x1000];
    single_rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    single_rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    single_rom[0x40 + 0x2c..0x40 + 0x30].copy_from_slice(&(t as u32).to_le_bytes());
    let mut shdr = [0u8; 39];
    shdr[0] = 0x30;
    shdr[1] = 39;
    shdr[2] = 54;
    shdr[3] = 1; // n = 1 (only slot 0 exists)
    shdr[8] = 10; // rel_es = 10
    shdr[9] = 1; // rel_n = 1
    shdr[34] = 13; // viol_es = 13
    shdr[35] = 0; // viol_n = 0
    single_rom[t..t + 39].copy_from_slice(&shdr);
    let sp0 = t + 39;
    single_rom[sp0] = 0x04; // PROP_LIMIT
    single_rom[sp0 + 14..sp0 + 18].copy_from_slice(&0x0000_0000u32.to_le_bytes()); // 0..=0
    single_rom[sp0 + 41] = 1;
    let srel = t + 39 + 54;
    // Target missing policy slot 1 -> rejected.
    single_rom[srel..srel + 10].copy_from_slice(&[0x01, 0x01, 0x00, 0x10, 0, 0, 0, 0, 0, 0]);
    let vb_bad_target = Vbios::new(&single_rom, 0, single_rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_bad_target, 8, &mut |at, b| buf[at as usize] = b).is_none());
    // Target emitted policy slot 0 -> accepted.
    single_rom[srel + 1] = 0x00;
    let vb_ok_target = Vbios::new(&single_rom, 0, single_rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_ok_target, 8, &mut |at, b| buf[at as usize] = b).is_some());

    // PWR_VIOLATION full declared extent: a final 13-byte PROPGAIN record with only 11 bytes
    // remaining in ROM must be rejected even though PROPGAIN only reads bytes 0..11; full 13
    // bytes (and full unsupported entries) succeed.
    single_rom[t + 35] = 1; // viol_n = 1
    let sviol = srel + 10;
    single_rom[sviol..sviol + 13].copy_from_slice(&[
        0x01, 0x01, 0x01, 0x00, 0x08, 0x00, 0x80, 0x1a, 0x06, 0, 0, 0, 0,
    ]);
    let vb_viol_trunc = Vbios::new(&single_rom[..sviol + 11], 0, (sviol + 11) as u32, 0).unwrap();
    assert!(emit(&vb_viol_trunc, 8, &mut |at, b| buf[at as usize] = b).is_none());
    let vb_viol_ok = Vbios::new(&single_rom[..sviol + 13], 0, (sviol + 13) as u32, 0).unwrap();
    assert!(emit(&vb_viol_ok, 8, &mut |at, b| buf[at as usize] = b).is_some());

    // PROPGAIN `(policyRelIdxFirst, policyRelIdxLast)` validation against `emitted_rel_mask`:
    // (a) `0..=0` already succeeded above while rel[0] is emitted; half-`0xff` and inverted
    //     ranges must be rejected even while rel[0] is emitted.
    for (first, last) in [(0xffu8, 0u8), (0u8, 0xffu8), (1u8, 0u8)] {
        single_rom[sviol + 9] = first;
        single_rom[sviol + 10] = last;
        let vb_bad_range =
            Vbios::new(&single_rom[..sviol + 13], 0, (sviol + 13) as u32, 0).unwrap();
        assert!(
            emit(&vb_bad_range, 8, &mut |at, b| buf[at as usize] = b).is_none(),
            "PROPGAIN range ({first:#x}, {last:#x}) must be rejected"
        );
    }

    // (b) When rel[0] is dropped due to a missing target policy, PROP_LIMIT with unused
    //     `0xff`/`0xff` endpoints passes sub-group 0 validation, so PROPGAIN `0..=0` must be
    //     rejected against the final `emitted_rel_mask` while `(0xff, 0xff)` stays accepted.
    single_rom[sp0 + 14..sp0 + 18].copy_from_slice(&0x0000_ffffu32.to_le_bytes());
    single_rom[srel + 1] = 0x01; // target missing policy slot 1 -> rel[0] dropped
    single_rom[sviol + 9] = 0;
    single_rom[sviol + 10] = 0;
    let vb_dropped_rel0 = Vbios::new(&single_rom[..sviol + 13], 0, (sviol + 13) as u32, 0).unwrap();
    assert!(emit(&vb_dropped_rel0, 8, &mut |at, b| buf[at as usize] = b).is_none());

    single_rom[sviol + 9] = 0xff;
    single_rom[sviol + 10] = 0xff;
    let vb_unused_sentinel =
        Vbios::new(&single_rom[..sviol + 13], 0, (sviol + 13) as u32, 0).unwrap();
    assert!(emit(&vb_unused_sentinel, 8, &mut |at, b| buf[at as usize] = b).is_some());

    // `numLimitInputs` checked addition: 255 total inputs on policy 0 succeeds (`1 + 8*29 + 22`),
    // while 256 (`1 + 8*29 + 23`) rejects the group instead of silently saturating to 255.
    let mut ovf_rom = vec![0u8; 0x2000];
    ovf_rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    ovf_rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    ovf_rom[0x40 + 0x2c..0x40 + 0x30].copy_from_slice(&(t as u32).to_le_bytes());
    let mut ohdr = [0u8; 39];
    ohdr[0] = 0x30;
    ohdr[1] = 39;
    ohdr[2] = 54;
    ohdr[3] = 10; // slot 0 WORKLOAD_SINGLE_1X + slots 1..=9 PROP_LIMIT
    ohdr[8] = 10; // rel_es = 10
    ohdr[9] = 29; // rel_n = 29 WEIGHT relationships targeting policy 0
    ovf_rom[t..t + 39].copy_from_slice(&ohdr);
    let op0 = t + 39;
    ovf_rom[op0] = 0x0a; // WORKLOAD_SINGLE_1X (policy 0)
    ovf_rom[op0 + 41] = 1;
    for pi in 1usize..=8 {
        let pe = op0 + pi * 54;
        ovf_rom[pe] = 0x04; // PROP_LIMIT referencing rel[0..=28] (+29 each -> +232)
        ovf_rom[pe + 14] = 0;
        ovf_rom[pe + 15] = 28;
        ovf_rom[pe + 41] = 1;
    }
    let pe9 = op0 + 9 * 54;
    ovf_rom[pe9] = 0x04; // PROP_LIMIT referencing rel[0..=21] (+22 -> total 1 + 232 + 22 = 255)
    ovf_rom[pe9 + 14] = 0;
    ovf_rom[pe9 + 15] = 21;
    ovf_rom[pe9 + 41] = 1;
    let orel = op0 + 10 * 54;
    for ri in 0usize..29 {
        ovf_rom[orel + ri * 10..orel + ri * 10 + 4].copy_from_slice(&[0x01, 0x00, 0x00, 0x10]);
    }
    let vb_255 = Vbios::new(&ovf_rom, 0, ovf_rom.len() as u32, 0).unwrap();
    buf.fill(0);
    assert!(emit(&vb_255, 8, &mut |at, b| buf[at as usize] = b).is_some());
    assert_eq!(buf[0xa0 + 5], 255);

    ovf_rom[pe9 + 15] = 22; // +23 -> 256 overflows u8
    let vb_256 = Vbios::new(&ovf_rom, 0, ovf_rom.len() as u32, 0).unwrap();
    assert!(emit(&vb_256, 8, &mut |at, b| buf[at as usize] = b).is_none());
}

#[test]
fn emit_volt_policy_rejects_partial_multi_rail_mask_intersection() {
    let (mut rom, base, exp) = synthetic_gv100_volt_rom(300_000, 1_000_000, 800_000);
    // Replace VOLT_POLICY[0] at 0x0600 + exp (physical 0x800) with a multi-rail policy
    // (`type = 0x05`) requesting rail mask `0b11` (rails 0 and 1).
    let pt = (0x0600u32 + exp) as usize;
    rom[pt..pt + 5].copy_from_slice(&[0x10, 5, 9, 1, 0]); // ver=0x10, hs=5, es=9, n=1, perf_idx=0
    rom[pt + 5] = 0x05; // multi-rail policy
    rom[pt + 6..pt + 10].copy_from_slice(&0b11u32.to_le_bytes());

    let vb = Vbios::new(&rom, 0, base, exp).unwrap();
    let mut pbuf = vec![0u8; pmu_volt::SS_SIZE_VOLT_POLICY_SET as usize];
    // Partial intersection (only rail 0 emitted) must be rejected.
    assert!(emit_volt_policy(&vb, 0b01, &mut |at, b| pbuf[at as usize] = b).is_none());
    // Full rail set present preserves the original 0b11 rail mask.
    pbuf.fill(0);
    assert_eq!(
        emit_volt_policy(&vb, 0b11, &mut |at, b| pbuf[at as usize] = b),
        Some(0x01)
    );
    let e0 = pmu_volt::VOLT_POLICY_HDR_BYTES;
    assert_eq!(
        u32::from_le_bytes(pbuf[e0 + 8..e0 + 12].try_into().unwrap()),
        0b11
    );
}

#[test]
fn vbios_volt_config_pwm_quantum_uses_configured_step_without_flooring_at_default() {
    let (mut rom, base, exp) = synthetic_gv100_volt_rom(300_000, 1_000_000, 800_000);
    // 108 MHz UTILSCLK / 270 kHz = period 400 -> 1_000_000 / 400 = 2_500 uV calibrated step.
    let dt = (0x0500u32 + exp) as usize;
    let d0 = dt + 4;
    rom[d0 + 4..d0 + 8].copy_from_slice(&270_000u32.to_le_bytes());
    let vb = Vbios::new(&rom, 0, base, exp).unwrap();
    let cfg = parse_volt_config(&vb, 400).unwrap();
    assert_eq!(cfg.raw_period, 400);
    assert_eq!(cfg.volt_step_uv, 2_500);
    assert_eq!(cfg.pwm_quantum_uv(), 2_500);

    // Fallback to default VOLT_STEP_UV only when no calibrated step is available (`0`).
    let mut uncal = cfg;
    uncal.volt_step_uv = 0;
    assert_eq!(uncal.pwm_quantum_uv(), pmu_volt::VOLT_STEP_UV);
}

#[test]
fn volt_device_and_policy_reject_truncated_declared_table_extent() {
    // 1) Declared 32-byte VOLT_DEVICE record with only 28 bytes left in ROM must be rejected
    //    even though `parse_volt_device_at` only reads bytes 0..28, while complete 32-byte
    //    records (and complete tables with skipped unsupported entries) still pass.
    let (rom, base, exp) = synthetic_gv100_volt_rom(300_000, 1_000_000, 800_000);
    // VOLT_DEVICE sits at physical 0x700 (hs=4, es=32, n=2 -> ends at 0x744).
    let mut dev_rom = rom.clone();
    dev_rom[0x703] = 1; // n=1 -> declared end = 0x724
    let full_dev = &dev_rom[..0x724];
    let vb_dev_ok = Vbios::new(full_dev, 0, base, exp).unwrap();
    assert!(emit_volt_device(&vb_dev_ok, 0x00a0, &mut |_, _| {}).is_some());
    assert!(parse_volt_config(&vb_dev_ok, 0x00a0).is_some());
    // Truncate last 4 bytes (28 bytes remain for a declared 32-byte record): must reject.
    let trunc_dev = &dev_rom[..0x720];
    let vb_dev_trunc = Vbios::new(trunc_dev, 0, base, exp).unwrap();
    assert!(emit_volt_device(&vb_dev_trunc, 0x00a0, &mut |_, _| {}).is_none());
    assert!(parse_volt_config(&vb_dev_trunc, 0x00a0).is_none());

    // 2) Declared 9-byte v1 VOLT_POLICY single-rail record with only 5 bytes left in ROM must
    //    be rejected even though SINGLE_RAIL only reads bytes 0..5.
    // VOLT_POLICY sits at physical 0x800 (hs=5, es=9, n=1 -> declared end = 0x80e).
    let full_pol = &rom[..0x80e];
    let vb_pol_ok = Vbios::new(full_pol, 0, base, exp).unwrap();
    assert_eq!(
        emit_volt_policy(&vb_pol_ok, 0x01, &mut |_, _| {}),
        Some(0x01)
    );
    let trunc_pol = &rom[..0x80a]; // hs=5 + 5 bytes of a declared 9-byte record
    let vb_pol_trunc = Vbios::new(trunc_pol, 0, base, exp).unwrap();
    assert!(emit_volt_policy(&vb_pol_trunc, 0x01, &mut |_, _| {}).is_none());

    // Complete table with an unsupported trailing entry still skips it cleanly when it fits.
    let mut skip_rom = rom.clone();
    skip_rom[0x803] = 2; // n=2 -> declared end = 0x817
    skip_rom[0x80e] = 0x00; // unsupported policy type at slot 1
    let vb_skip_ok = Vbios::new(&skip_rom[..0x817], 0, base, exp).unwrap();
    assert_eq!(
        emit_volt_policy(&vb_skip_ok, 0x01, &mut |_, _| {}),
        Some(0x01)
    );
    let vb_skip_trunc = Vbios::new(&skip_rom[..0x816], 0, base, exp).unwrap();
    assert!(emit_volt_policy(&vb_skip_trunc, 0x01, &mut |_, _| {}).is_none());

    // 3) THERM_CHANNEL table declaring a 5-byte entry with only 3 bytes (`01 00 05`) left
    //    in ROM must fall back to TSENSE (0), while all 5 bytes select provider 5.
    let mut th_rom = vec![0u8; 0x200];
    th_rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    th_rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    let tc = 0x100usize;
    th_rom[0x40 + 0x48..0x40 + 0x4c].copy_from_slice(&(tc as u32).to_le_bytes());
    th_rom[tc..tc + 4].copy_from_slice(&[0x10, 4, 5, 1]); // ver=0x10, hs=4, es=5, n=1
    th_rom[tc + 4..tc + 9].copy_from_slice(&[0x01, 0x00, 0x05, 0x00, 0x00]);
    let vb_tc_trunc = Vbios::new(&th_rom[..tc + 7], 0, (tc + 7) as u32, 0).unwrap();
    assert_eq!(therm_channel0_gpu_provider(&vb_tc_trunc), 0);
    let vb_tc_ok = Vbios::new(&th_rom[..tc + 9], 0, (tc + 9) as u32, 0).unwrap();
    assert_eq!(therm_channel0_gpu_provider(&vb_tc_ok), 5);
}

#[test]
fn pwr_violation_rejects_zero_stride_and_short_propgain_while_accepting_complete_unsupported() {
    let mut rom = vec![0u8; 0x800];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    let t = 0x200usize;
    rom[0x40 + 0x2c..0x40 + 0x30].copy_from_slice(&(t as u32).to_le_bytes());
    // Minimal valid PWR_POLICY v3x table: hs=39, es=54, n=1, rel_es=4, rel_n=0, viol_es=13, viol_n=1.
    let mut hdr = [0u8; 39];
    hdr[0] = 0x30;
    hdr[1] = 39;
    hdr[2] = 54;
    hdr[3] = 1;
    hdr[8] = 4;
    hdr[9] = 0;
    hdr[10..14].copy_from_slice(&[0xff; 4]);
    hdr[34] = 13; // viol_es
    hdr[35] = 1; // viol_n
    rom[t..t + 39].copy_from_slice(&hdr);
    let p0 = t + 39;
    rom[p0] = 0x05; // HW_THRESHOLD
    rom[p0 + 1] = 0;
    rom[p0 + 6..p0 + 10].copy_from_slice(&250_000u32.to_le_bytes());
    rom[p0 + 10..p0 + 14].copy_from_slice(&250_000u32.to_le_bytes());
    rom[p0 + 41] = 1;
    let viol_base = t + 39 + 54;

    let mut out = vec![0u8; GROUPS[8].region as usize];

    // 1) `viol_n > 0 && viol_es == 0` must be rejected.
    let mut zero_es = rom.clone();
    zero_es[t + 34] = 0;
    zero_es[t + 35] = 1;
    let vb_zero = Vbios::new(&zero_es, 0, zero_es.len() as u32, 0).unwrap();
    assert!(emit(&vb_zero, 8, &mut |at, b| out[at as usize] = b).is_none());

    // 2) Recognized PROPGAIN record (`b0 & 0x07 == 0x01`) with `viol_es < 13` must be rejected.
    let mut short_pg = rom.clone();
    short_pg[t + 34] = 12;
    short_pg[viol_base] = 0x01; // PROPGAIN
    short_pg[viol_base + 9] = 0xff;
    short_pg[viol_base + 10] = 0xff;
    let vb_short_pg = Vbios::new(&short_pg, 0, short_pg.len() as u32, 0).unwrap();
    assert!(emit(&vb_short_pg, 8, &mut |at, b| out[at as usize] = b).is_none());

    // 3) Complete unsupported violation record (`b0 & 0x07 == 0x02`, `viol_es = 4`) is accepted
    //    and skipped cleanly without setting `viol_mask`.
    let mut unsup = rom.clone();
    unsup[t + 34] = 4;
    unsup[viol_base] = 0x02;
    let vb_unsup = Vbios::new(&unsup[..viol_base + 4], 0, (viol_base + 4) as u32, 0).unwrap();
    out.fill(0);
    assert!(emit(&vb_unsup, 8, &mut |at, b| out[at as usize] = b).is_some());
    let sub2 = 0x42b0usize;
    assert_eq!(
        u32::from_le_bytes(out[sub2..sub2 + 4].try_into().unwrap()),
        0x00ff_ff01
    );
    assert_eq!(u16::from_le_bytes([out[sub2 + 4], out[sub2 + 5]]), 0);
    assert_eq!(
        u32::from_le_bytes(out[sub2 + 8..sub2 + 12].try_into().unwrap()),
        0
    );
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

#[test]
fn fan_stop_pwr_topology_validates_against_pwr_channel_mask_not_pwr_device_mask() {
    use crate::gpu::fan_cooler::{
        emit_pmu_fan_policy_group, pct_to_fxp16_16, PwmSource, VbiosFanConfig,
        COOLER_TYPE_ACTIVE_PWM, POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM,
    };

    // Build a synthetic ROM where `PWR_DEVICE` (GROUPS[6], BIT 'P' slot 0x28) and `PWR_CHANNEL`
    // (GROUPS[7], BIT 'P' slot 0x3c Power Topology Table 2.0) have distinct active bitmasks:
    // - PWR_DEVICE slots 0 and 6 active (mask 0x41; bit 5 CLEAR, bit 6 SET).
    // - PWR_CHANNEL slots 0, 1 (SENSOR) and 5 (SUMMATION) active (mask 0x23; bit 5 SET, bit 6 CLEAR).
    let mut rom = vec![0u8; 0x800];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    // DCB header at 0x0c0 with I2C device table at 0x100 (1 INA3221 entry, type 0x4e).
    rom[0x36..0x38].copy_from_slice(&0x00c0u16.to_le_bytes());
    rom[0x0c0 + 0x12..0x0c0 + 0x14].copy_from_slice(&0x0100u16.to_le_bytes());
    rom[0x100..0x104].copy_from_slice(&[0x40, 4, 1, 4]);
    rom[0x104] = 0x4e; // INA3221

    // BIT 'P' slot 0x28 -> Power Sensors / PWR_DEVICE table at 0x140 (hs=4, es=13, n=7).
    let pdev = 0x140usize;
    rom[0x40 + 0x28..0x40 + 0x2c].copy_from_slice(&(pdev as u32).to_le_bytes());
    rom[pdev..pdev + 4].copy_from_slice(&[0x20, 4, 13, 7]);
    rom[pdev + 4] = 0x01; // slot 0: I2C INA3221 (dev 0)
    rom[pdev + 4 + 6 * 13] = 0x01; // slot 6: I2C INA3221 (dev 0); slot 5 left 0

    // BIT 'P' slot 0x3c -> Power Topology / PWR_CHANNEL table at 0x240 (hs=6, es=22, n=7, rel_es=6, rel_n=2).
    let pch = 0x240usize;
    rom[0x40 + 0x3c..0x40 + 0x40].copy_from_slice(&(pch as u32).to_le_bytes());
    rom[pch..pch + 6].copy_from_slice(&[0x20, 6, 22, 7, 6, 2]);
    rom[pch + 6] = 0x01; // ch 0: SENSOR
    rom[pch + 6 + 22] = 0x01; // ch 1: SENSOR
    let ch5 = pch + 6 + 5 * 22;
    rom[ch5] = 0x02; // ch 5: SUMMATION over rels [0..=1]
    rom[ch5 + 14] = 0;
    rom[ch5 + 15] = 1;
    let rels = pch + 6 + 7 * 22;
    rom[rels..rels + 6].copy_from_slice(&[0x01, 0, 0x00, 0x10, 0, 0]);
    rom[rels + 6..rels + 12].copy_from_slice(&[0x01, 1, 0x00, 0x10, 0, 0]);

    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    // Confirm GROUPS[6] (`PWR_DEVICE`, 0x27) emits mask 0x41 and GROUPS[7] (`PWR_CHANNEL`, 0x28)
    // emits mask 0x23, and `pwr_channel_mask(&vb)` returns the `PWR_CHANNEL` mask (0x23).
    let mut g6_hdr = [0u8; 16];
    emit(&vb, 6, &mut |at, b| {
        if (at as usize) < g6_hdr.len() {
            g6_hdr[at as usize] = b;
        }
    })
    .expect("GROUPS[6] PWR_DEVICE emits");
    assert_eq!(u32::from_le_bytes(g6_hdr[8..12].try_into().unwrap()), 0x41);
    let mut g7_hdr = [0u8; 16];
    emit(&vb, 7, &mut |at, b| {
        if (at as usize) < g7_hdr.len() {
            g7_hdr[at as usize] = b;
        }
    })
    .expect("GROUPS[7] PWR_CHANNEL emits");
    assert_eq!(u32::from_le_bytes(g7_hdr[8..12].try_into().unwrap()), 0x23);
    let ch_mask = pwr_channel_mask(&vb).expect("PWR_CHANNEL mask parsed");
    assert_eq!(ch_mask, 0x23);

    // Construct an active FanStop policy targeting channel 5 (present in PWR_CHANNEL 0x23,
    // absent in PWR_DEVICE 0x41) -> accepted; channel 6 (present in PWR_DEVICE 0x41, absent
    // in PWR_CHANNEL 0x23) -> rejected.
    let mut cfg = VbiosFanConfig::EMPTY;
    cfg.coolers[0].active = true;
    cfg.coolers[0].cooler_type = COOLER_TYPE_ACTIVE_PWM;
    cfg.coolers[0].pwm_source = PwmSource::SciFan;
    cfg.coolers[0].pwm_source_resolved = true;
    cfg.coolers[0].freq_hz = 25_000;
    cfg.coolers[0].pwm_min_pct = 28;
    cfg.coolers[0].pwm_max_pct = 100;
    let p = &mut cfg.policies[0];
    p.active = true;
    p.policy_type = POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM;
    p.cooler_idx = 0;
    p.sampling_period_ms = 100;
    p.use_pwm = true;
    p.therm_ch_idx = 0;
    p.fan_stop_supported = true;
    p.fan_stop_power_min_hold_time_ms = 5_000;
    p.ctrl.iir_gain_min = 0x0100;
    p.ctrl.iir_gain_max = 0x0800;
    p.ctrl.iir_gain_short_term = 0x0400;
    p.ctrl.iir_filter_power = 2;
    p.ctrl.iir_long_term_sampling_ratio = 4;
    p.ctrl.iir_filter_lower_hysteresis = 4 << 8;
    p.ctrl.iir_filter_upper_hysteresis = 16 << 8;
    p.ctrl.fan_stop_enable = true;
    p.ctrl.fan_stop_lower_limit = 40 << 8;
    p.ctrl.fan_stop_upper_limit = 55 << 8;
    p.ctrl.fan_stop_lower_hysteresis = 20_000;
    p.ctrl.fan_stop_upper_hysteresis = 45_000;
    p.ctrl.fan_stop_iir_gain_power = 0x0200;
    p.ctrl.curve_tj = [50 << 8, 60 << 8, 80 << 8];
    p.ctrl.curve_pwm = [
        pct_to_fxp16_16(28),
        pct_to_fxp16_16(45),
        pct_to_fxp16_16(100),
    ];
    p.fan_stop_pwr_topology_idx = 5;
    assert_eq!(
        emit_pmu_fan_policy_group(&cfg, 0x01, 0xffff, ch_mask, &mut |_, _| {}),
        Some(0x01)
    );
    cfg.policies[0].fan_stop_pwr_topology_idx = 6;
    assert_eq!(
        emit_pmu_fan_policy_group(&cfg, 0x01, 0xffff, ch_mask, &mut |_, _| {}),
        None
    );
}
