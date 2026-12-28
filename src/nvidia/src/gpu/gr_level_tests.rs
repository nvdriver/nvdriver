extern crate std;
use super::*;
use std::{string::String, vec::Vec};

fn hex(text: &str) -> u64 {
    u64::from_str_radix(text, 16).unwrap_or_else(|_| panic!("hex field {text:?}"))
}

fn image(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// Replays the register accesses, delays and assertions of one oracle row.
struct Replay<'a> {
    tokens: Vec<&'a str>,
    at: usize,
    line: usize,
}

impl<'a> Replay<'a> {
    fn new(events: &'a str, line: usize) -> Self {
        Self {
            tokens: events.split_whitespace().collect(),
            at: 0,
            line,
        }
    }
    fn next(&mut self, kind: &str) -> Vec<u64> {
        let token = *self
            .tokens
            .get(self.at)
            .unwrap_or_else(|| panic!("row {}: {kind} after the last original event", self.line));
        let (found, rest) = token.split_once(':').unwrap();
        assert_eq!(found, kind, "row {} event {}: {token}", self.line, self.at);
        self.at += 1;
        rest.split(':').map(hex).collect()
    }
    fn finished(&self) {
        assert_eq!(self.at, self.tokens.len(), "row {}: events left", self.line);
    }
}

impl RegisterIo for Replay<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let fields = self.next("r");
        assert_eq!(fields[0], u64::from(offset), "row {}", self.line);
        Ok(fields[1] as u32)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        let fields = self.next("w");
        assert_eq!(
            (fields[0], fields[1]),
            (u64::from(offset), u64::from(value)),
            "row {}",
            self.line
        );
        Ok(())
    }
}

impl FuseDiagnostics for Replay<'_> {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        assert_eq!(self.next("A"), [0x8e], "row {}", self.line);
        Ok(())
    }
}

impl FalconIo for Replay<'_> {
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        assert_eq!(self.next("du"), [u64::from(microseconds)]);
        Ok(())
    }
}

fn physical_image(digest: &str) -> Option<Vec<u8>> {
    let path = std::env::var_os("NV_RS_PHYSICAL_PROM")?;
    let bytes = std::fs::read(path).unwrap();
    // The row names the image the original ran on; the comparison below
    // fails on a different one.
    assert_eq!(digest.len(), 64);
    Some(bytes)
}

#[test]
#[ignore = "requires the hash-pinned original Graphics level oracle"]
fn compare_original_graphics_level() {
    let oracle = std::fs::read_to_string(
        std::env::var_os("NV_RS_GRAPHICS_LEVEL_ORACLE").expect("generate the oracle first"),
    )
    .unwrap();
    let mut records: Vec<EngineRecord> = Vec::new();
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    let (mut refused_tables, mut parsed_tokens) = (0usize, 0usize);
    for (number, line) in oracle.lines().enumerate() {
        let line_number = number + 1;
        let fields: Vec<&str> = line.split(';').collect();
        *counts.entry(fields[0].into()).or_default() += 1;
        match fields[0] {
            "T" => {
                let bytes = image(fields[2]);
                assert_eq!(bytes.len(), 100 * hex(fields[1]) as usize);
                records = bytes
                    .chunks(100)
                    .map(|record| EngineRecord::from_bytes(record).unwrap())
                    .collect();
            }
            "E" => {
                let (descriptor, initial, status, busy) = (
                    hex(fields[1]) as u32,
                    hex(fields[2]) != 0,
                    hex(fields[3]) as u32,
                    hex(fields[4]) != 0,
                );
                let mut io = Replay::new(fields[5], line_number);
                let answer = engine_busy(&mut io, &records, descriptor).unwrap();
                io.finished();
                match answer {
                    Ok(found) => assert_eq!((0, found), (status, busy), "row {line_number}"),
                    Err(found) => {
                        assert_eq!((found.0, initial), (status, busy), "row {line_number}")
                    }
                }
            }
            "F" => {
                let (guard, status, value) = (
                    hex(fields[3]) != 0,
                    hex(fields[4]) as u32,
                    hex(fields[5]) as u32,
                );
                assert_eq!(status, 0);
                let mut io = Replay::new(fields[6], line_number);
                let found = match fields[1] {
                    "q" => {
                        assert_eq!(hex(fields[2]) as u32, FUSE_GPC_MASK_ID);
                        fuse_gpc_mask(&mut io, false, guard)
                    }
                    _ => fuse_read(&mut io, false, guard, hex(fields[2]) as u32),
                };
                io.finished();
                assert_eq!(found, Ok(value), "row {line_number}");
            }
            "X" => {
                let (status, base) = (hex(fields[4]) as u32, hex(fields[5]) as u32);
                assert_eq!(
                    base,
                    if fields[2] == "fecs" {
                        FECS_BASE
                    } else {
                        GPCCS_BASE
                    }
                );
                if fields[1] == "L" {
                    assert_eq!((FALCON_LOAD_STATUS.0, ""), (status, fields[6]));
                } else {
                    let mut io = Replay::new(fields[6], line_number);
                    assert_eq!(falcon_unload(&mut io, base), Ok(NvStatus(status)));
                    io.finished();
                }
            }
            "Q" => {
                // Neither GV100 function stores Pmu+5de (the second byte listed).
                let expected = if fields[1] == "330" {
                    "_nv052503rm"
                } else {
                    "_nv052489rm"
                };
                assert_eq!(fields[2], expected);
                assert!(fields[4].split_whitespace().all(|byte| byte == "0"));
            }
            "P" => {
                let (present, byte_5de) = (hex(fields[1]) != 0, hex(fields[2]) != 0);
                let (controls, features, answer) = (
                    hex(fields[5]) as u32,
                    hex(fields[6]) as u32,
                    hex(fields[7]) != 0,
                );
                assert_eq!(features, PG_CONTROL_0_FEATURES);
                if let Some(found) = pg_controls(present, byte_5de) {
                    assert_eq!(found, controls, "row {line_number}");
                }
                assert_eq!(
                    lpwr_feature_supported(controls, features, 0, 2),
                    answer,
                    "row {line_number}"
                );
            }
            "V" | "VP" => {
                let bytes = if fields[0] == "V" {
                    image(fields[8])
                } else if let Some(bytes) = physical_image(fields[8]) {
                    bytes
                } else {
                    continue;
                };
                assert_eq!(bytes.len(), hex(fields[4]) as usize);
                let pointers = VbiosPointers {
                    table_438: hex(fields[1]) as u32,
                    expansion_124c: hex(fields[2]) as u32,
                    base_1250: hex(fields[3]) as u32,
                };
                let (status, version, count) = (
                    hex(fields[5]) as u32,
                    hex(fields[6]) as u32,
                    hex(fields[7]) as u32,
                );
                match vbios_overrides(&bytes, pointers) {
                    Ok(Ok(table)) => assert_eq!(
                        (0, table.version, table.count),
                        (status, version, count),
                        "row {line_number}"
                    ),
                    Ok(Err(found)) => assert_eq!(found.0, status, "row {line_number}"),
                    Err(_) => refused_tables += 1,
                }
            }
            "W" | "WP" => {
                let bytes = if fields[0] == "W" {
                    image(fields[4])
                } else if let Some(bytes) = physical_image(fields[4]) {
                    bytes
                } else {
                    continue;
                };
                if let Some(found) = bit_perf_table_438(&bytes, hex(fields[1]) as u32) {
                    assert_eq!(u64::from(found), hex(fields[3]), "row {line_number}");
                    parsed_tokens += 1;
                } else {
                    assert_eq!(fields[0], "W", "the physical image must parse");
                }
            }
            "D" => {
                let images: Vec<(u32, u32, u8)> = fields[2]
                    .split(',')
                    .filter(|text| !text.is_empty())
                    .map(|text| {
                        let words: Vec<u64> = text.split(':').map(hex).collect();
                        (words[0] as u32, words[1] as u32, words[2] as u8)
                    })
                    .collect();
                let (expansion, base) = vbios_expansion(images.iter().copied());
                assert_eq!(u64::from(expansion), hex(fields[1]), "row {line_number}");
                let first = images.iter().find(|image| image.2 == 0);
                assert_eq!(base, first.map_or(0, |image| image.1));
            }
            "M" => {
                let (bound, byte_21c0, byte_2c8) = (
                    hex(fields[1]) != 0,
                    hex(fields[2]) != 0,
                    hex(fields[3]) != 0,
                );
                assert_eq!(bound, GV100_PMGR_2C8, "row {line_number}");
                assert_eq!(
                    pmgr_051499_acts(byte_21c0, byte_2c8),
                    hex(fields[5]) != 0,
                    "row {line_number}"
                );
                if !pmgr_051499_acts(byte_21c0, byte_2c8) {
                    assert_eq!((hex(fields[4]), fields[6]), (0, ""), "row {line_number}");
                }
            }
            other => panic!("row kind {other}"),
        }
    }
    let count = |kind: &str| counts.get(kind).copied().unwrap_or(0);
    assert!(
        count("E") >= 150
            && count("F") >= 90
            && count("X") >= 60
            && count("Q") == 2
            && count("P") >= 9
            && count("V") >= 130
            && count("W") >= 110
            && count("D") >= 40
            && count("M") == 6
            && refused_tables <= 30
            && parsed_tokens >= 30,
        "{counts:?} {refused_tables} {parsed_tokens}"
    );
}

struct Registers(Vec<(u32, u32)>, Vec<String>);
impl RegisterIo for Registers {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.1.push(std::format!("r:{offset:x}"));
        Ok(self
            .0
            .iter()
            .find(|(register, _)| *register == offset)
            .map_or(0, |(_, value)| *value))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.1.push(std::format!("w:{offset:x}:{value:x}"));
        Ok(())
    }
}
impl FalconIo for Registers {
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        self.1.push(std::format!("du:{microseconds}"));
        Ok(())
    }
}

#[test]
fn a_halted_falcon_unload_masks_its_interrupts_only() {
    let mut io = Registers(Vec::new(), Vec::new());
    assert_eq!(falcon_unload(&mut io, FECS_BASE), Ok(NvStatus::OK));
    assert_eq!(io.1, ["r:409048", "du:1", "w:409014:ffffffff"]);
    let mut io = Registers(std::vec![(0x41a048, 7)], Vec::new());
    assert_eq!(falcon_unload(&mut io, GPCCS_BASE), Ok(NvStatus::OK));
    assert_eq!(
        io.1,
        ["r:41a048", "w:41a048:4", "du:1", "w:41a014:ffffffff"]
    );
}

#[test]
fn a_gv100_has_no_power_gating_control() {
    // The Pmu byte +5de is never set on a GV100, so the mask is empty and
    // the query of _nv033722rm is false whatever the feature word holds.
    let controls = pg_controls(true, false).unwrap();
    assert_eq!(controls, 0);
    assert!(!lpwr_feature_supported(
        controls,
        PG_CONTROL_0_FEATURES,
        0,
        2
    ));
    assert!(lpwr_feature_supported(1, PG_CONTROL_0_FEATURES, 0, 2));
    assert_eq!(pg_controls(true, true), None);
    assert!(!lpwr_feature_supported(
        PG_CONTROLS_ALL,
        PG_CONTROL_0_FEATURES,
        0x15,
        2
    ));
}

#[test]
fn a_table_of_unused_entries_overrides_nothing() {
    // The shape of the traced V100's table: version 0x20, 9-byte entries
    // whose id byte is zero.
    let mut bytes = std::vec![0u8; 0x80];
    bytes[0x10..0x14].copy_from_slice(&[0x20, 4, 9, 2]);
    bytes[0x14..0x1d].copy_from_slice(&[0, 8, 0, 0, 0, 8, 0, 0x19, 0x10]);
    let pointers = VbiosPointers {
        table_438: 0x10,
        expansion_124c: 0x1000,
        base_1250: 0x40,
    };
    assert_eq!(
        vbios_overrides(&bytes, pointers),
        Ok(Ok(OverrideTable {
            version: 0x20,
            count: 0
        }))
    );
    bytes[0x1d] = 3;
    assert_eq!(
        vbios_overrides(&bytes, pointers),
        Ok(Ok(OverrideTable {
            version: 0x20,
            count: 1
        }))
    );
    let none = VbiosPointers {
        table_438: 0,
        ..pointers
    };
    assert_eq!(vbios_overrides(&bytes, none), Ok(Err(GENERIC)));
}

/// The chain kernel/gr_bringup.rs runs on the image it reads through the
/// PROM window: image list, BIT header, 'P' token, table.
#[test]
#[ignore = "requires the image captured from the traced V100"]
fn the_captured_v100_image_gives_a_table_without_entries() {
    use crate::gpu::{rom_bit, rom_descriptors};
    let prom = std::fs::read(
        std::env::var_os("NV_RS_PHYSICAL_PROM").expect("path of the captured PROM image"),
    )
    .unwrap();
    assert_eq!(prom.len(), 0x80000);
    let list = rom_descriptors::parse_owned_gv100::<7>(&prom).unwrap();
    assert_eq!(list.entries().len(), 6);
    let end = list
        .entries()
        .iter()
        .map(|entry| entry.relative_offset + entry.bytes)
        .max()
        .unwrap();
    assert_eq!(end, 0x4fa00);
    let (expansion, base) = vbios_expansion(
        list.entries()
            .iter()
            .map(|entry| (entry.relative_offset, entry.bytes, entry.code_type)),
    );
    assert_eq!((expansion, base), (0x11800, 0xe400));
    let image = &prom[..end as usize];
    let bit = rom_bit::locate(image, 0).unwrap();
    assert_eq!((bit.status, bit.offset), (NvStatus::OK, 0x1b0));
    let pointer = bit_perf_table_438(image, bit.offset).unwrap();
    assert_eq!(pointer, 0x21a33);
    let pointers = VbiosPointers {
        table_438: pointer,
        expansion_124c: expansion,
        base_1250: base,
    };
    assert_eq!(
        vbios_overrides(image, pointers),
        Ok(Ok(OverrideTable {
            version: 0x20,
            count: 0
        }))
    );
    // The same answer on the whole window: the table lies inside the list.
    assert_eq!(
        vbios_overrides(&prom, pointers),
        vbios_overrides(image, pointers)
    );
}

/// The GTX 1050 Ti (GP107) board ROM chain: image offsets, lengths and code
/// types read from the 512 KiB PROM dump. Six images end at 0x3E800; +1250 is
/// the first legacy image length (0xF000) and +124c the 0xe0 offset above it
/// (0x1F800 - 0xF000 = 0x10800), so the Perf/Clock tables land above the
/// 129024 B pci_map_rom extent.
#[test]
fn the_gp107_six_image_chain_expands_at_124c() {
    let images = [
        (0x0000_0000u32, 0x0000_f000u32, 0x00u8),
        (0x0000_f000, 0x0001_0800, 0x03),
        (0x0001_f800, 0x0000_dc00, 0xe0),
        (0x0002_d400, 0x0000_b600, 0xe0),
        (0x0003_8a00, 0x0000_0a00, 0x70),
        (0x0003_9400, 0x0000_5400, 0x70),
    ];
    assert_eq!(vbios_expansion(images.iter().copied()), (0x10800, 0xf000));
}
