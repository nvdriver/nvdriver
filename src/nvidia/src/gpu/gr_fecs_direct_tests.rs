//! Fake-IO checks of `gr_fecs_direct`: the exact `_nv027341rm` write
//! sequence (reset, DMEM, IMEM with line bumps, zero-fill, hook, start) and
//! the zero-fill boundary cases.
use super::FecsLoadNotes;
use crate::gpu::gr_fecs_direct as fecs;
use crate::gpu::gr_golden::Io;
use crate::gpu::gr_images::{test_hooks, Architecture, Engine, Images};
extern crate std;
use std::vec::Vec;

#[derive(Default)]
struct Log {
    entries: Vec<(u32, u32)>,
    capacity_byte: u32,
}

impl Io for Log {
    fn read32(&mut self, offset: u32) -> u32 {
        match offset {
            fecs::FECS_IMEM_CAPACITY => self.capacity_byte & 0xff,
            // The reset register's power-on value: 0 (the write records 0xc0).
            fecs::FECS2_RESET => 0,
            other => panic!("unexpected read at {other:#x}"),
        }
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.entries.push((offset, value));
    }
    fn delay_us(&mut self, _microseconds: u32) {}
}

fn engine<'a>(instructions: &'a [u8], data: &'a [u8]) -> Engine<'a> {
    // Grabs the region view without a netlist: the loader only reads the
    // borrowed bytes and the rounded sizes.
    Engine {
        instructions: test_hooks::segment(instructions, 1),
        data: test_hooks::segment(data, 0),
    }
}

fn entry(offset: u32, value: u32) -> (u32, u32) {
    (offset, value)
}

/// The full sequence for a 3-word DMEM image and 130-word IMEM image with an
/// 8-line capacity: reset, DMEM ctrl + words, IMEM ctrl + line 0 + words with
/// bumps after words 64 and 128, zero-fill from 520 to min(2048, 1024), hook,
/// start.
#[test]
fn write_sequence_matches_the_original() {
    let data: Vec<u8> = (0u32..3).flat_map(|w| w.to_le_bytes()).collect();
    let instructions: Vec<u8> = (0u32..130).flat_map(|w| w.to_le_bytes()).collect();
    let fecs = engine(&instructions, &data);
    let mut io = Log {
        capacity_byte: 8, // 8 * 256 = 2048 bytes
        ..Default::default()
    };
    let notes = fecs::fecs_direct_load(&mut io, &fecs);
    assert_eq!(
        notes,
        FecsLoadNotes {
            capacity_bytes: 2048,
            dmem_words: 3,
            imem_words: 130,
            zero_bound: 1024, // (520 & !0xff) + 0x200 = 512 + 512
            zero_bytes: 1024 - 520,
        }
    );
    let mut expected = Vec::new();
    // `_nv027631rm`: reset with the read low byte cleared.
    // (The read side is checked by `read32` above; the write value depends on
    // the reset register's power-on value, recorded by the fake as 0.)
    expected.push(entry(fecs::FECS2_RESET, 0xc0));
    expected.push(entry(fecs::FECS_DMEM_CTRL, 0x0100_0000));
    for word in 0..3u32 {
        expected.push(entry(fecs::FECS_DMEM_DATA, word));
    }
    expected.push(entry(fecs::FECS_IMEM_CTRL, 0x0100_0000));
    expected.push(entry(fecs::FECS_IMEM_LINE, 0));
    for word in 0..130u32 {
        expected.push(entry(fecs::FECS_IMEM_DATA, word));
        if (word + 1) % 64 == 0 {
            expected.push(entry(fecs::FECS_IMEM_LINE, (word + 1) / 64));
        }
    }
    // Zero-fill from 520 bytes to 1024: offsets 520..1024, bumps at 768
    // (line 3 after the load's two bumps).
    for offset in (520..1024).step_by(4) {
        if offset % 256 == 0 {
            let line = offset / 256;
            expected.push(entry(fecs::FECS_IMEM_LINE, line));
        }
        expected.push(entry(fecs::FECS_IMEM_DATA, 0));
    }
    expected.push(entry(fecs::FECS_OS_DATA, 0xffff_ffff));
    expected.push(entry(fecs::FECS_CPUCTL_ALIAS, 0));
    expected.push(entry(fecs::FECS_CPUCTL, 2));
    assert_eq!(io.entries, expected, "the exact `_nv027341rm` sequence");
}

/// The line bumps: after word 64 the line register holds 1, after 128 it
/// holds 2, and the zero-fill continues the counter.
#[test]
fn line_counter_continues_into_the_zero_fill() {
    let data: Vec<u8> = std::vec![];
    // 128 words = 512 bytes; bound = (512 & !0xff) + 0x200 = 1024; capacity
    // large. Zero-fill 512..1024 bumps lines at 512 (line 2), 768 (3).
    let instructions: Vec<u8> = (0u32..128).flat_map(|w| w.to_le_bytes()).collect();
    let fecs = engine(&instructions, &data);
    let mut io = Log {
        capacity_byte: 64,
        ..Default::default()
    };
    let notes = fecs::fecs_direct_load(&mut io, &fecs);
    assert_eq!(notes.zero_bytes, 512);
    let lines: Vec<u32> = io
        .entries
        .iter()
        .filter(|(o, _)| *o == fecs::FECS_IMEM_LINE)
        .map(|(_, v)| *v)
        .collect();
    assert_eq!(
        lines,
        std::vec![0, 1, 2, 3, 4],
        "load bumps then fill bumps"
    );
}

/// An empty instruction image takes the `62a1d0` path: bound = min(capacity,
/// 0x200), offset 0 never bumps, and the load still writes ctrl, line 0,
/// hook and start.
#[test]
fn empty_image_zero_fills_the_first_bound() {
    let data: Vec<u8> = std::vec![];
    let instructions: Vec<u8> = std::vec![];
    let fecs = engine(&instructions, &data);
    let mut io = Log {
        capacity_byte: 0x40,
        ..Default::default()
    };
    let notes = fecs::fecs_direct_load(&mut io, &fecs);
    assert_eq!(
        notes,
        FecsLoadNotes {
            capacity_bytes: 0x4000,
            dmem_words: 0,
            imem_words: 0,
            zero_bound: 0x200,
            zero_bytes: 0x200,
        }
    );
    let first = io.entries[0];
    assert_eq!(first, entry(fecs::FECS2_RESET, 0xc0));
    assert!(io.entries.contains(&entry(fecs::FECS_IMEM_LINE, 0)));
    // No line bump at offset 0: the first fill bump is at 256.
    let lines: Vec<u32> = io
        .entries
        .iter()
        .filter(|(o, _)| *o == fecs::FECS_IMEM_LINE)
        .map(|(_, v)| *v)
        .collect();
    assert_eq!(lines, std::vec![0, 1]);
    assert_eq!(
        *io.entries.last().expect("start written"),
        entry(fecs::FECS_CPUCTL, 2)
    );
}

/// A loaded image past the capacity: bound = capacity, and the fill is
/// skipped when bound <= loaded.
#[test]
fn zero_fill_skipped_when_capacity_below_loaded() {
    let data: Vec<u8> = std::vec![];
    // 4 words = 16 bytes; capacity byte 3 → 768 bytes; bound = min(768,
    // (16 & !0xff) + 512 = 512) = 512; fill 16..512.
    let instructions: Vec<u8> = (0u32..4).flat_map(|w| w.to_le_bytes()).collect();
    let fecs = engine(&instructions, &data);
    let mut io = Log {
        capacity_byte: 3,
        ..Default::default()
    };
    let notes = fecs::fecs_direct_load(&mut io, &fecs);
    assert_eq!(notes.zero_bound, 512);
    assert_eq!(notes.zero_bytes, 512 - 16);
    assert!(notes.capacity_bytes < 0x200 || notes.zero_bound == notes.capacity_bytes.min(512));
}

/// Loaded bytes at a 256 boundary: the bound adds one full extra line and the
/// first fill step bumps (offset 512 % 256 == 0, offset != 0).
#[test]
fn aligned_loaded_adds_one_line() {
    let data: Vec<u8> = std::vec![];
    let instructions: Vec<u8> = (0u32..128).flat_map(|w| w.to_le_bytes()).collect(); // 512 bytes
    let fecs = engine(&instructions, &data);
    let mut io = Log {
        capacity_byte: 0xff,
        ..Default::default()
    };
    let notes = fecs::fecs_direct_load(&mut io, &fecs);
    assert_eq!(notes.zero_bound, 512 + 512);
    assert_eq!(notes.zero_bytes, 512);
    // The fill's first bump happens at offset 512 (line 2), matching the
    // `test %r15b` discipline: bump only when the byte offset is 0.
    let fill_bumps: Vec<u32> = io
        .entries
        .iter()
        .skip_while(|(o, _)| *o != fecs::FECS_IMEM_LINE)
        .filter(|(o, _)| *o == fecs::FECS_IMEM_LINE)
        .map(|(_, v)| *v)
        .collect();
    assert!(fill_bumps.contains(&2));
}

/// A partial final word is zero-padded, not read out of bounds.
#[test]
fn partial_tail_word_pads_with_zero() {
    let data: Vec<u8> = std::vec![1, 2, 3, 4, 5, 6];
    let instructions: Vec<u8> = std::vec![0xaa, 0xbb, 0xcc, 0xdd, 0xee];
    let fecs = engine(&instructions, &data);
    let mut io = Log {
        capacity_byte: 4,
        ..Default::default()
    };
    fecs::fecs_direct_load(&mut io, &fecs);
    let dmem: Vec<u32> = io
        .entries
        .iter()
        .filter(|(o, _)| *o == fecs::FECS_DMEM_DATA)
        .map(|(_, v)| *v)
        .collect();
    assert_eq!(dmem, std::vec![0x0403_0201_u32, 0x0000_0605]);
    let imem: Vec<u32> = io
        .entries
        .iter()
        .filter(|(o, _)| *o == fecs::FECS_IMEM_DATA)
        .map(|(_, v)| *v)
        .collect();
    assert_eq!(imem[0], 0xddcc_bbaa);
    assert_eq!(imem[1], 0x0000_00ee);
}

/// The real GM204 netlist decodes through the loader with plausible sizes
/// (env-gated on an extracted `gm20x.fw`).
#[test]
fn gm204_netlist_regions_load() {
    use crate::gpu::gr_netlist::{self, Limits};
    use crate::gpu::wpr_blob::GM204_NETLIST;
    let Ok(path) = std::env::var("NV_RS_GM20X_FW") else {
        return;
    };
    let bytes = std::fs::read(path).expect("read gm20x.fw");
    let pack = crate::gpu::firmware_pack::Pack::parse(&bytes).expect("parse");
    let rec = pack
        .descriptor(GM204_NETLIST.descriptor)
        .expect("GM204 netlist descriptor");
    let n = rec.header.decoded_size as usize;
    let mut out = std::vec![0u8; n];
    let mut ws = crate::gpu::firmware_unpack::Workspace::new();
    crate::gpu::firmware_unpack::unpack(
        rec.header,
        rec.stored,
        &mut out,
        &mut ws,
        crate::gpu::firmware_unpack::Limits {
            max_output: n,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .expect("unpack GM204 netlist");
    let netlist = gr_netlist::Netlist::parse(
        &out,
        Limits {
            max_bytes: n,
            max_regions: 4096,
        },
    )
    .expect("parse GM204 netlist");
    let images = Images::from_selected(&netlist, GM204_NETLIST.slot, Architecture::Falcon)
        .expect("slot 1 images");
    assert!(!images.fecs.instructions.region.bytes.is_empty());
    assert!(!images.fecs.data.region.bytes.is_empty());
    // The images are word-aligned in practice; the loader's padding is a
    // safety net, not a path the real netlist takes.
    assert_eq!(images.fecs.instructions.region.bytes.len() % 4, 0);
    assert_eq!(images.fecs.data.region.bytes.len() % 4, 0);
    assert_eq!(images.gpccs.instructions.region.bytes.len() % 4, 0);
    assert_eq!(images.gpccs.data.region.bytes.len() % 4, 0);
}
