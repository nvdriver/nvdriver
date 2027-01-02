//! Expected words are what stock 580.178.04's own functions wrote when they ran offline (`host_vectors.txt`, from
//! `nvx/check_memory_host.py` of vbios-lab), and what stock wrote on a real GTX 750 Ti. The images are the made
//! ones of the word tests, with the bytes of the clock rows of these boards that the rules read.

extern crate std;
use std::vec::Vec;

use super::super::tests::{Board, Rom, CLOCK, GM107, HEADER, PASCAL, TWEAK};
use super::*;
use crate::le;

const ROW: usize = 20 + 11;

/// A used row of the clock table: its clock, and its bytes 9 to 16.
type Row = (u16, [u8; 8]);

/// The number of calls in `host_vectors.txt`.
const CALLS: usize = 48;

/// The used rows of the GTX 750 Ti with the recording.
#[rustfmt::skip]
const GTX_750_TI: [Row; 4] = [
    (162, [0x05, 0x02, 0x70, 0x02, 0x44, 0x00, 0x4f, 0x00]),
    (540, [0x05, 0x02, 0x70, 0x02, 0x44, 0x00, 0x4f, 0x00]),
    (1200, [0x27, 0x4e, 0xf0, 0x04, 0xf2, 0x88, 0xff, 0x00]),
    (3500, [0x50, 0xa0, 0xf4, 0x04, 0xf2, 0x00, 0xff, 0x00]),
];

fn chip(id: u32) -> BootId {
    BootId::from_pmc_boot(0, id << 20)
}

fn image(id: u32, rows: &[Row]) -> Rom {
    let board = Board {
        chip: id,
        strap: 0,
        kind: 3,
        info3: 3,
        limit: 0,
        pll: if id < 0x130 { &GM107 } else { &PASCAL },
        scripts: &[],
    };
    let mut rom = Rom::new(&board, rows.len(), 1, 0);
    for (i, (mhz, bytes)) in rows.iter().enumerate() {
        let at = CLOCK + HEADER + i * ROW;
        rom.put16(at + 2, *mhz);
        rom.put(at + 9, bytes);
        rom.put(at + 20, &[i as u8 + 1]);
        // A timing entry with a CL.
        rom.put(TWEAK + 6 + (i + 1) * (0x44 + 12) + 4, &[5]);
    }
    rom
}

fn run(rom: &Rom, id: u32, mhz: u32) -> Result<Vec<Word>, Refusal> {
    let mut image = VbiosImage::open(|at| le::get::u32(&rom.bytes, at as usize), false)?;
    let mut words = Vec::new();
    host_words(&mut image, chip(id), (0, mhz), &mut |word| words.push(word))?;
    Ok(words)
}

fn hex(text: &str) -> u32 {
    u32::from_str_radix(text, 16).expect(text)
}

#[test]
fn words_of_stock_for_each_board() {
    let (mut id, mut rows, mut calls) = (0, Vec::<Row>::new(), 0);
    for line in include_str!("host_vectors.txt").lines() {
        let words: Vec<&str> = line.split(' ').collect();
        match words[0] {
            "board" => (id, rows) = (hex(words[1]), Vec::new()),
            "row" => {
                let mut bytes = [0; 8];
                for (i, byte) in bytes.iter_mut().enumerate() {
                    *byte = hex(&words[2][2 * i..2 * i + 2]) as u8;
                }
                rows.push((words[1].parse().unwrap(), bytes));
            }
            "call" => {
                let expected = words[2..].iter().map(|word| {
                    let mut part = word.split(['/', '=']).map(hex);
                    let mut next = || part.next().unwrap();
                    Word {
                        address: next(),
                        mask: next(),
                        value: next(),
                    }
                });
                let expected: Vec<Word> = expected.collect();
                let mhz = words[1].parse().unwrap();
                assert_eq!(run(&image(id, &rows), id, mhz), Ok(expected), "{line}");
                calls += 1;
            }
            _ => assert!(line.starts_with('#'), "{line}"),
        }
    }
    assert_eq!(calls, CALLS);
}

/// The clock rows of a GTX 750 Ti. Stock's own switch from 405 to 2700 MHz and back, in a recording of the card.
#[test]
fn both_directions_on_a_recorded_card() {
    let rom = image(0x117, &GTX_750_TI);
    let low = [0x1005, 0x142, 0x1707, 0x3000_f707, 0x2244_4f10, 0x04cc_001f];
    let high = [
        0x5_0050,
        0x143,
        0x170f,
        0x3000_f507,
        0x22f2_ff10,
        0x04cc_003f,
    ];
    let order = [
        0x10_f468, 0x10_f420, 0x10_f400, 0x10_f410, 0x10_f440, 0x10_f444,
    ];
    for (present, new, start, before, after) in [
        (405, 2700, low, low, high),
        // On the way down, the low values are there before the script.
        (2700, 405, high, low, low),
    ] {
        let mut card = start;
        for (mhz, expected) in [(clock_before(present * 1000), before), (new, after)] {
            let words = run(&rom, 0x117, mhz).unwrap();
            assert!(words.iter().map(|w| w.address).eq(order));
            for (value, word) in card.iter_mut().zip(&words) {
                *value = *value & !word.mask | word.value;
            }
            assert_eq!(card, expected, "{present} to {new}, {mhz}");
        }
    }
}

#[test]
fn the_clock_before_the_script() {
    let clocks = [
        0, 49_999, 50_000, 405_000, 405_999, 500_000, 500_001, 2_700_000,
    ];
    let expected = [162, 162, 50, 405, 405, 500, 162, 162];
    assert_eq!(clocks.map(clock_before), expected);
}

#[test]
fn unused_and_equal_fields_are_left_alone() {
    // Two rows: byte 15 is not 0 but the same in both, and all else is 0.
    let same = [0, 0, 0, 0, 0, 0, 0x53, 0];
    let mut rows = [(405, same), (2700, same)];
    assert_eq!(run(&image(0x117, &rows), 0x117, 2700), Ok(Vec::new()));
    // One half differs: only that half is written. Pascal has one more field, byte 16.
    rows[0].1[6] = 0x43;
    rows[0].1[7] = 0x80;
    let word = |address, mask, value| Word {
        address,
        mask,
        value,
    };
    let maxwell = word(0x10_f440, 0xf000, 0x5000);
    let pascal = word(0x9a_0440, 0xf0ff, 0x5000);
    assert_eq!(run(&image(0x117, &rows), 0x117, 2700), Ok([maxwell].into()));
    assert_eq!(run(&image(0x132, &rows), 0x132, 2700), Ok([pascal].into()));
}

#[test]
fn refusals() {
    let rom = image(0x117, &GTX_750_TI);
    assert_eq!(run(&rom, 0x140, 405), Err(Refusal::Chip));
    assert_eq!(run(&rom, 0x117, 0), Err(Refusal::ClockRange));
    // A clock of 0 is refused before the tables are read.
    let mut broken = image(0x117, &GTX_750_TI);
    broken.put(CLOCK, &[0]);
    assert_eq!(run(&broken, 0x117, 0), Err(Refusal::ClockRange));
    let error = run(&broken, 0x117, 405);
    assert!(matches!(error, Err(Refusal::ClockTable(_))), "{error:?}");
    let mut empty = image(0x117, &GTX_750_TI);
    empty.put(CLOCK + HEADER + 20, &[0xff]);
    let lowest = GTX_750_TI[0].0.into();
    assert_eq!(run(&empty, 0x117, lowest), Err(Refusal::NoTiming));
}

#[test]
fn result_buffer_sizes() {
    // Stock gave 0x38 on the recorded GTX 750 Ti, which has a display object. 0x30 follows from the steps without one.
    let with = [
        Step::Op22(0xa),
        Step::Op22(0xb),
        Step::Op34(0xc),
        Step::Op34(0xd),
    ];
    let without = [Step::Op34(0xa), Step::Delay { ns: 1000 }, Step::Op34(0xb)];
    let most = |steps: &[Step]| steps.iter().map(|step| step.result_bytes()).max();
    assert_eq!((most(&with), most(&without)), (Some(0x38), Some(0x30)));
    assert_eq!(Step::Op16.result_bytes(), 0);
}
