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

/// The copy-out header names the same device table as the SET group, so its
/// slot count is the same mask-derived value: 8 on the reference card (mask
/// 0x83), 16 for the PCIe board (mask 0x83ff). A mismatch is a copy-out
/// shape the PMU rejects (PC 0xc1dc on this board).
#[test]
fn copy_out_header_slots_follow_the_highest_device_bit() {
    assert_eq!(copy_out_byte(0x83, 7, 4), 8);
    assert_eq!(copy_out_byte(0x83ff, 7, 4), 16);
}

#[test]
fn pwr_device_header_slots_follow_the_highest_device_bit() {
    // Reference card: one type-2 at bit 7 -> 8, the old hard-coded value.
    assert_eq!(pwr_device_slots(0x83), 8);
    // PCIe board: devices through bit 15 -> 16, not 8.
    assert_eq!(pwr_device_slots(0x83ff), 16);
    assert_eq!(pwr_device_slots(0), 0);
    assert_eq!(pwr_device_slots(0x8000_0001), 32);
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

/// The policy table (P slot 0x2c) type-0x01 entry is the board envelope; the
/// class-0x29 entry 2 block in the stock surface must carry the same triplet
/// at `0x1c158` (min), `0x1c15c` (rated) and `0x1c160` (max).
#[test]
fn board_power_limit_matches_the_vbios_when_fixture_present() {
    let Ok(rom) = std::env::var("NV_RS_V100_VBIOS") else {
        return;
    };
    let rom = std::fs::read(rom).unwrap();
    let bit = (0..rom.len() - 4)
        .find(|&i| &rom[i..i + 4] == b"BIT\0")
        .unwrap() as u32
        - 2;
    let vb = Vbios::new(&rom, bit, 0xe400, 0x1fc00 - 0xe400).unwrap();
    let limit = board_power_limit(&vb).expect("board policy");
    assert_eq!(limit.min_mw, 100_000);
    assert_eq!(limit.rated_mw, 250_000);
    assert_eq!(limit.max_mw, 250_000);
    assert_ne!(limit.max_mw, 300_000);

    let Ok(surf) = std::env::var("NV_RS_V100_SURF") else {
        return;
    };
    let surf = std::fs::read(surf).unwrap();
    let at = 0x1c158;
    let u = |o: usize| u32::from_le_bytes(surf[o..o + 4].try_into().unwrap());
    assert_eq!(
        (u(at), u(at + 4), u(at + 8)),
        (limit.min_mw, limit.rated_mw, limit.max_mw),
        "class-0x29 entry 2 must carry the VBIOS policy"
    );
}

/// A P slot-0x2c policy table at `0x100` with one `entry_len`-byte entry.
fn policy_rom(entry: &[u8], es: u8, n: u8) -> Vec<u8> {
    let mut rom = rom_with_p(0x40);
    rom[0x40 + 0x2c..0x40 + 0x30].copy_from_slice(&0x100u32.to_le_bytes());
    let t = 0x100;
    rom[t] = 0x30;
    rom[t + 1] = 4;
    rom[t + 2] = es;
    rom[t + 3] = n;
    rom[t + 4..t + 4 + entry.len()].copy_from_slice(entry);
    rom
}

fn policy_entry(ty: u8, min: u32, rated: u32, max: u32) -> [u8; 14] {
    let mut e = [0u8; 14];
    e[0] = ty;
    e[2..6].copy_from_slice(&min.to_le_bytes());
    e[6..10].copy_from_slice(&rated.to_le_bytes());
    e[10..14].copy_from_slice(&max.to_le_bytes());
    e
}

#[test]
fn board_power_limit_decodes_the_policy_entry() {
    let rom = policy_rom(&policy_entry(0x01, 100_000, 250_000, 250_000), 14, 1);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(
        board_power_limit(&vb),
        Some(BoardPowerLimit {
            min_mw: 100_000,
            rated_mw: 250_000,
            max_mw: 250_000,
        })
    );
}

#[test]
fn board_power_limit_refuses_a_malformed_policy() {
    // Stride too short for the triplet.
    let rom = policy_rom(&policy_entry(0x01, 100_000, 250_000, 250_000), 13, 1);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(board_power_limit(&vb), None);

    // No type-0x01 entry.
    let rom = policy_rom(&policy_entry(0x04, 1_000, 250_000, 250_000), 14, 1);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(board_power_limit(&vb), None);

    // Inverted triplet.
    let rom = policy_rom(&policy_entry(0x01, 250_000, 100_000, 250_000), 14, 1);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(board_power_limit(&vb), None);

    // The generic GV100 ceiling is not a board value.
    let rom = policy_rom(&policy_entry(0x01, 100_000, 300_001, 300_001), 14, 1);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(board_power_limit(&vb), None);

    // Two board entries are ambiguous.
    let mut two = [0u8; 28];
    two[..14].copy_from_slice(&policy_entry(0x01, 100_000, 250_000, 250_000));
    two[14..].copy_from_slice(&policy_entry(0x01, 100_000, 200_000, 200_000));
    let rom = policy_rom(&two, 14, 2);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(board_power_limit(&vb), None);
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

/// The #136 PCIe board: four type-2 devices sharing inputs. The sub-group layout for
/// that has no stock reference, so both the SET group and the copy-out shape refuse it.
#[test]
fn several_type_2_devices_are_refused() {
    let rom = rom_with_pwr_devices(
        &[2, 2, 1, 1, 1, 1, 2, 2, 1, 1, 0, 0, 0, 0, 0, 1],
        &[(0, 0, 2), (1, 1, 3), (6, 1, 2), (7, 5, 6)],
    );
    assert_eq!(pwr_device_header(&rom), None);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), None);
}

/// `Vbios::remap`: slots at or below the legacy image length are used as-is; a slot
/// above it is an offset into the expanded image and gets `expansion` added.
#[test]
fn p_slots_above_the_legacy_image_use_the_expansion() {
    let mut rom = vec![0u8; 0x400];
    rom[..7].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0]);
    rom[7] = 1; // version
    rom[8] = 12; // header size
    rom[9] = 6; // token size
    rom[10] = 1; // one token
    rom[12] = 0x50; // 'P'
    rom[13] = 2;
    rom[14..16].copy_from_slice(&0xa0u16.to_le_bytes());
    rom[16..18].copy_from_slice(&0x80u16.to_le_bytes());
    let p = 0x80usize;
    rom[p + 0x48..p + 0x4c].copy_from_slice(&0x150u32.to_le_bytes());
    rom[p + 0x4c..p + 0x50].copy_from_slice(&0x100u32.to_le_bytes());
    let vb = Vbios::new(&rom, 0, 0x100, 0x200).expect("P token");
    assert_eq!(vb.p_fan_mgmt_table(), Some(0x350));
    assert_eq!(vb.table(0x4c), Some(0x100));
    assert_eq!(vb.table(0xa0), None);
}

/// Real 88.00.48.00.02 image: BIT 'P' slot `0x48` is the fan-management table
/// at `0x330f4` (tag `0x10`, header 9, entry 5, count 32), not the class-0x25
/// table `0x12` (that is the captured `0x1a5e0` pointer).
#[test]
fn real_rom_p_slot_0x48_is_fan_management_when_present() {
    let Ok(path) = std::env::var("NV_RS_VBIOS_ROM") else {
        return;
    };
    let rom = std::fs::read(path).expect("rom");
    let bit = (0..rom.len() - 4)
        .find(|&i| &rom[i..i + 4] == b"BIT\0")
        .expect("BIT") as u32
        - 2;
    let parsed =
        crate::gpu::rom_descriptors::parse_owned_gv100::<64>(&rom).expect("owned descriptors");
    let (expansion, base) = crate::gpu::gr_level::vbios_expansion(
        parsed
            .entries()
            .iter()
            .map(|e| (e.relative_offset, e.bytes, e.code_type)),
    );
    let vb = Vbios::new(&rom, bit, base, expansion).expect("P token");
    let at = vb.p_fan_mgmt_table().expect("table 0x12");
    assert_eq!(at, 0x330f4);
    assert_eq!(&rom[at..at + 4], &[0x10, 0x09, 0x05, 0x20]);
}

/// The class-0x25 THERM group captured from the stock INIT is a single-entry
/// header with VBIOS table 0x12 = 0x1a5e0; both 0x220/0x410 regions are zero
/// apart from that header.
#[test]
fn class25_group_matches_the_stock_capture() {
    let mut primary = [0xffu8; CLASS25_REGION as usize];
    let mut copy = [0xffu8; CLASS25_COPY_REGION as usize];
    emit_class25(&mut primary, &mut copy).expect("class25 regions");
    assert_eq!(&primary[..CLASS25_HEADER.len()], &CLASS25_HEADER);
    assert!(primary[CLASS25_HEADER.len()..].iter().all(|&b| b == 0));
    assert!(copy.iter().all(|&b| b == 0));
    assert_eq!(
        u32::from_le_bytes(primary[12..16].try_into().expect("table pointer")),
        CLASS25_TABLE_12
    );
    assert_eq!(CLASS25_TABLE_12, 0x1a5e0);
    assert_eq!(
        CLASS25_HEADER,
        [
            0x01, 0xff, 0x25, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xe0, 0xa5,
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]
    );
}

#[test]
fn class25_short_buffers_are_refused() {
    assert_eq!(emit_class25(&mut [0u8; 0x21f], &mut [0u8; 0x410]), None);
    assert_eq!(emit_class25(&mut [0u8; 0x220], &mut [0u8; 0x40f]), None);
}

#[test]
fn group_headers_match_the_fresh_stock_init_capture() {
    // Fresh stock INIT (module reload, read-only capture) and the post-INIT
    // capture agree: [0]/[1] is per class, not a constant `01 ff`.
    let want = [
        (0x01, 0x04),
        (0x02, 0x03),
        (0x02, 0xff),
        (0x05, 0xff),
        (0x01, 0xff),
        (0x01, 0xff),
        (0x01, 0xff),
        (0x01, 0xff),
        (0x01, 0xff),
    ];
    for (group, header) in GROUPS.iter().zip(want) {
        assert_eq!(group.header, header, "class {:#x}", group.class);
    }
}
