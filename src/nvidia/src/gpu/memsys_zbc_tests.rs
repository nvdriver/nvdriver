extern crate std;
use super::*;
use crate::gpu::gr_load_sequence::tests::{hex, inputs, row, words, Replay};
use crate::gpu::gr_load_sequence::{Idle, Lpwr, Overrides};
use std::{string::String, vec::Vec};

pub(crate) fn oracle() -> String {
    std::fs::read_to_string(
        std::env::var_os("NV_RS_GRAPHICS_ZBC_ORACLE").expect("generate the oracle first"),
    )
    .unwrap()
}

/// The four state fields of an oracle row: scalars, colours, depths, stencils.
pub(crate) fn tables(fields: &[&str]) -> Tables {
    let scalars = words(fields[0]);
    let mut tables = Tables::allocated();
    tables.colour_mask = scalars[0];
    tables.colour_last = scalars[1] as u32;
    tables.global_mask = scalars[2];
    tables.default_colours = scalars[3] as u32;
    tables.default_depths = scalars[4] as u32;
    tables.depth_last = scalars[5] as u32;
    tables.default_stencils = scalars[6] as u32;
    tables.stencil_last = scalars[7] as u32;
    for (index, text) in fields[1].split(',').enumerate() {
        let entry: Vec<u32> = text.split(':').map(|word| hex(word) as u32).collect();
        tables.colours[index] = Colour {
            ltc: [entry[0], entry[1], entry[2], entry[3]],
            graphics: [entry[4], entry[5], entry[6], entry[7]],
            format: entry[8],
            references: entry[9],
        };
    }
    for (table, text) in [
        (&mut tables.depths, fields[2]),
        (&mut tables.stencils, fields[3]),
    ] {
        for (index, text) in text.split(',').enumerate() {
            let entry: Vec<u32> = text.split(':').map(|word| hex(word) as u32).collect();
            table[index] = Scalar {
                value: entry[0],
                format: entry[1],
                references: entry[2],
            };
        }
    }
    tables
}

/// The setup field: MemorySystem+8cb1, +8cb2, +8cd0, +1339, OBJRC +164, +168, Graphics+1593.
pub(crate) fn setup(text: &str) -> (bool, bool, u32, u32, bool) {
    let setup = words(text);
    assert_eq!((setup[2], setup[3]), (0, 0), "rows stay inside the scope");
    (
        setup[0] != 0,
        setup[1] != 0,
        setup[4] as u32,
        setup[5] as u32,
        setup[6] != 0,
    )
}

#[test]
#[ignore = "requires the hash-pinned original ZBC oracle"]
fn compare_original_zbc_service() {
    let oracle = oracle();
    let (mut compared, mut failed, mut constants) = (0usize, 0usize, 0usize);
    for (number, line) in oracle.lines().enumerate() {
        let (kind, rest) = line.split_once(';').unwrap();
        let fields: Vec<&str> = rest.split(';').collect();
        match kind {
            "C" => {
                let colours = words(fields[0]);
                for (entry, default) in colours.chunks(9).zip(&DEFAULT_COLOURS[1..]) {
                    let ltc: Vec<u64> = default.ltc.iter().map(|&word| u64::from(word)).collect();
                    let graphics: Vec<u64> = default
                        .graphics
                        .iter()
                        .map(|&word| u64::from(word))
                        .collect();
                    // Each rodata record: four LTC words, four PGRAPH words, format.
                    assert_eq!(entry[..4], ltc[..]);
                    assert_eq!(entry[4..8], graphics[..]);
                    assert_eq!(entry[8], u64::from(default.format));
                }
                assert_eq!(words(fields[1]), [u64::from(DEFAULT_DEPTHS[1].0)]);
                assert_eq!(
                    words(fields[2]),
                    [
                        u64::from(DEFAULT_STENCILS[1].0),
                        u64::from(DEFAULT_STENCILS[1].1),
                        u64::from(DEFAULT_STENCILS[2].0),
                        u64::from(DEFAULT_STENCILS[2].1)
                    ]
                );
                constants += 1;
            }
            "Z" => {
                let mut load_fields: Vec<&str> = fields[..11].to_vec();
                load_fields.extend(["0", "", ""]);
                let row = row(&load_fields);
                let inputs = inputs(&row, &[]);
                let (disable_default_load, supported, rc_164, rc_168, gr_1593) = setup(fields[11]);
                let config = Config {
                    disable_default_load,
                    supported,
                    rc_164,
                    rc_168,
                    three_d: inputs.three_d,
                    gr_1593,
                    idle: inputs.idle(),
                    lpwr: inputs.lpwr(),
                    refused: Refused::default(),
                };
                let mut state = tables(&fields[12..16]);
                let mut io = Replay {
                    tokens: fields[21].split_whitespace().collect(),
                    at: 0,
                    line: number + 1,
                };
                let status = run(&mut io, &config, &mut state, 0).unwrap();
                assert_eq!(
                    io.at,
                    io.tokens.len(),
                    "row {}: original events left",
                    number + 1
                );
                assert_eq!(u64::from(status.0), hex(fields[16]), "row {}", number + 1);
                assert_eq!(state, tables(&fields[17..21]), "row {}", number + 1);
                compared += 1;
                failed += usize::from(status != NvStatus::OK);
            }
            // V and T run the original FIFO status query on transcript values;
            // gr_zbc's transcript test covers them.
            "V" | "T" | "L" => (),
            other => panic!("row kind {other}"),
        }
    }
    assert!(
        compared >= 200 && failed >= 20 && constants == 1,
        "{compared} {failed}"
    );
}

/// Counts register accesses and answers every read with zero.
#[derive(Default)]
struct Counting {
    accesses: usize,
    writes: Vec<(u32, u32)>,
    queries: usize,
}

impl Io for Counting {
    type Unavailable = ();
    fn read(&mut self, _offset: u32) -> Result<u32, ()> {
        self.accesses += 1;
        Ok(0)
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), ()> {
        self.accesses += 1;
        self.writes.push((offset, value));
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn timeout_check(&mut self, _line: u32) -> Result<NvStatus, ()> {
        Ok(TIMEOUT)
    }
    fn yield_now(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn engine_busy(&mut self) -> Result<Result<bool, NvStatus>, ()> {
        self.queries += 1;
        Ok(Ok(false))
    }
    fn idle_wait_trace(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn idle_timeout_dump(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn vbios_overrides(&mut self) -> Result<Result<Overrides, NvStatus>, ()> {
        panic!("not a ZBC service")
    }
    fn zbc_tables(&mut self, _argument: u32) -> Result<(), ()> {
        panic!("not a ZBC service")
    }
    fn lpwr_feature_supported(&mut self) -> Result<bool, ()> {
        Ok(false)
    }
}

fn config() -> Config {
    Config {
        disable_default_load: false,
        supported: true,
        rc_164: 0,
        rc_168: 0,
        three_d: true,
        gr_1593: true,
        idle: Idle {
            gr_50: false,
            gpu_915: true,
            gpu_917: false,
            gpu_918: false,
            gpu_919: false,
            gpu_926: false,
        },
        lpwr: Lpwr {
            mc_present: true,
            lpwr_present: true,
            lpwr_272: true,
            lpwr_11c0_present: true,
        },
        refused: Refused::default(),
    }
}

#[test]
fn a_new_object_gets_the_default_tables() {
    let mut tables = Tables::allocated();
    let mut io = Counting::default();
    assert_eq!(run(&mut io, &config(), &mut tables, 0), Ok(NvStatus::OK));
    // The traced V100 spends 527 lines here; 12 of them are the two status
    // words of the six FIFO engine queries.
    assert_eq!((io.accesses, io.queries), (527 - 12, 6));
    assert_eq!((tables.colour_mask, tables.global_mask), (0xfff0, 0xfff0));
    assert_eq!(
        (
            tables.default_colours,
            tables.colour_last,
            tables.default_depths,
            tables.depth_last,
            tables.default_stencils,
            tables.stencil_last
        ),
        (3, 3, 2, 2, 3, 3)
    );
    for (entry, default) in tables.colours[1..4].iter().zip(&DEFAULT_COLOURS) {
        assert_eq!(
            *entry,
            Colour {
                references: 1,
                ..*default
            }
        );
    }
    assert!(tables.colours[4..]
        .iter()
        .all(|entry| *entry == Colour::default()));
    assert_eq!(tables.depths[2].value, 0x3f80_0000);
    assert_eq!(tables.stencils[3].value, 0xff);
    // The PGRAPH words of the second colour and the last stencil.
    for offset in [0x418014, 0x418050, 0x41808c, 0x4180c8] {
        assert!(io.writes.contains(&(offset, 0x3f80_0000)));
    }
    assert!(io.writes.contains(&(0x418164, 0xff)));

    // A second run keeps the colours and writes depth and stencil again.
    let before = tables;
    let mut again = Counting::default();
    assert_eq!(run(&mut again, &config(), &mut tables, 0), Ok(NvStatus::OK));
    assert_eq!(tables, before);
    assert!(again.accesses < io.accesses);
    assert!(!again.writes.iter().any(|&(offset, _)| offset == 0x418014));
    assert!(again.writes.contains(&(0x418114, 0x3f80_0000)));
}

#[test]
fn refused_selectors_touch_nothing() {
    let cases: [fn(&mut Config, &mut Tables); 8] = [
        |config, _| config.refused.restore = true,
        |config, _| config.refused.memsys_1339 = true,
        |config, _| config.refused.memsys_8cd0 = true,
        |config, _| config.refused.gr_1591 = true,
        |config, _| config.refused.mig_in_use = true,
        |_, tables| tables.colour_mask = 0x1_0000,
        |_, tables| tables.depth_last = 16,
        |_, tables| tables.default_stencils = 16,
    ];
    for change in cases {
        let (mut config, mut tables) = (config(), Tables::allocated());
        change(&mut config, &mut tables);
        let before = tables;
        let mut io = Counting::default();
        assert!(matches!(
            run(&mut io, &config, &mut tables, 0),
            Err(Error::Unsupported(_))
        ));
        assert_eq!((io.accesses, tables), (0, before));
    }
    let mut io = Counting::default();
    assert!(run(&mut io, &config(), &mut Tables::allocated(), 1).is_err());
    assert_eq!(io.accesses, 0);
}

#[test]
fn without_an_mc_object_the_first_entry_ends_the_service() {
    let mut config = config();
    config.lpwr.mc_present = false;
    let mut tables = Tables::allocated();
    let mut io = Counting::default();
    assert_eq!(run(&mut io, &config, &mut tables, 0), Ok(NvStatus(0x56)));
    assert_eq!((tables.colour_last, tables.default_colours), (1, 3));
    assert_eq!(tables.default_depths, 0);
}

#[test]
fn the_constant_tables_are_those_of_a_new_and_of_a_started_object() {
    let mut tables = Tables::allocated();
    let mut io = Counting::default();
    assert_eq!(run(&mut io, &config(), &mut tables, 0), Ok(NvStatus::OK));
    assert_eq!(tables, LOADED);
    assert!(!tables.has_client_entries());
    for table in [&mut tables.depths, &mut tables.stencils] {
        table[15].value = 7;
    }
    tables.colours[3].references = 9;
    tables.assign(&ALLOCATED);
    assert_eq!(tables, Tables::allocated());
    tables.assign(&LOADED);
    assert_eq!(tables, LOADED);
}

/// The tables after a row of the client vectors.
fn change(tables: &mut Tables, text: &str) {
    let (mut fields, mut entries) = (Vec::new(), Vec::new());
    for field in text.split(' ') {
        match field.split_once('=') {
            Some((name, words)) => entries.push((name, words)),
            None => fields.push(hex(field)),
        }
    }
    let [colour_mask, colour_last, global_mask, scalars @ ..] = &fields[..] else {
        panic!("{text}")
    };
    (tables.colour_mask, tables.global_mask) = (*colour_mask, *global_mask);
    tables.colour_last = *colour_last as u32;
    let scalars: Vec<u32> = scalars.iter().map(|&scalar| scalar as u32).collect();
    let [default_colours, default_depths, depth_last, default_stencils, stencil_last] = scalars[..]
    else {
        panic!("{text}")
    };
    tables.default_colours = default_colours;
    (tables.default_depths, tables.depth_last) = (default_depths, depth_last);
    (tables.default_stencils, tables.stencil_last) = (default_stencils, stencil_last);
    for (name, words) in entries {
        let words: Vec<u32> = words.split(':').map(|word| hex(word) as u32).collect();
        let index = hex(&name[1..]) as usize;
        match (&name[..1], &words[..]) {
            ("c", &[a, b, c, d, e, f, g, h, format, references]) => {
                tables.colours[index] = Colour {
                    ltc: [a, b, c, d],
                    graphics: [e, f, g, h],
                    format,
                    references,
                };
            }
            (table @ ("d" | "s"), &[value, format, references]) => {
                let entry = Scalar {
                    value,
                    format,
                    references,
                };
                if table == "d" {
                    tables.depths[index] = entry;
                } else {
                    tables.stencils[index] = entry;
                }
            }
            _ => panic!("{name}"),
        }
    }
}

/// Parameters of a control from their dwords.
fn params(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// A client's entries: added, refused, read, kept while used and dropped, as by the original instructions.
#[test]
fn client_entries_match_stock() {
    let mut config = config();
    config.gr_1593 = false;
    config.lpwr.lpwr_present = false;
    let (mut tables, mut expected) = (Tables::allocated(), Tables::allocated());
    let mut rows = [0usize; 4];
    let mut statuses = std::collections::BTreeSet::new();
    let vectors = include_str!("memsys_zbc_client_vectors.txt");
    for (number, line) in vectors.lines().enumerate() {
        let line_number = number + 1;
        let fields: Vec<&str> = line.split(';').collect();
        let numbers = |field: usize| -> Vec<u32> {
            let parts = fields[field].split([':', ' ']);
            parts.map(|word| hex(word) as u32).collect()
        };
        let (state, events) = match fields[0] {
            "I" => (fields[1], ""),
            "S" => (fields[3], fields[4]),
            "D" => (fields[2], fields[3]),
            "E" => {
                let [table, index] = numbers(1)[..] else {
                    panic!("{line}")
                };
                let mut words = [0; 14];
                (words[11], words[13]) = (index, table);
                let mut reply = params(&words);
                let status = table_entry(&tables, &mut reply);
                words[..10].copy_from_slice(&numbers(3));
                (words[10], words[12]) = (numbers(4)[0], numbers(5)[0]);
                assert_eq!(status.0, numbers(2)[0], "line {line_number}");
                assert_eq!(reply, params(&words), "line {line_number}");
                rows[3] += 1;
                continue;
            }
            _ => continue,
        };
        let mut io = Replay {
            tokens: events.split_whitespace().collect(),
            at: 0,
            line: line_number,
        };
        match fields[0] {
            "I" => {
                tables.assign(&LOADED);
                expected = Tables::allocated();
                rows[0] += 1;
            }
            "S" => {
                let words = numbers(1);
                let request = match words[..] {
                    [1, ref words @ ..] => Request::colour(&params(words)),
                    [2, ref words @ ..] => Request::depth(&params(words)),
                    [3, ref words @ ..] => Request::stencil(&params(words)),
                    _ => panic!("{line}"),
                };
                let status = set(&mut io, &config, &mut tables, &request.unwrap()).unwrap();
                assert_eq!(status.0, numbers(2)[0], "line {line_number}");
                statuses.insert(status.0);
                rows[1] += 1;
            }
            _ => {
                let in_use = numbers(1) != [0, 0];
                let status = release(&mut io, &config, &mut tables, in_use).unwrap();
                // The caller in the original drops the status, so the vectors do not have it.
                let last = events.split(' ').next_back().unwrap();
                let expected = match last.split_once(':') {
                    Some(("stop" | "start", status)) => hex(status) as u32,
                    _ if last == "dump" => TIMEOUT.0,
                    _ => 0,
                };
                assert_eq!(status.0, expected, "line {line_number}");
                rows[2] += 1;
            }
        }
        assert_eq!(io.at, io.tokens.len(), "line {line_number}: events left");
        change(&mut expected, state);
        assert_eq!(tables, expected, "line {line_number}");
    }
    assert!(
        rows[0] >= 3 && rows[1] >= 50 && rows[2] >= 12 && rows[3] >= 18,
        "{rows:?}"
    );
    assert_eq!(
        statuses.into_iter().collect::<Vec<_>>(),
        [0, 0x40, 0x65, 0x80]
    );
}

#[test]
fn short_parameters_and_an_unsupported_state_are_refused() {
    let words = [1, 2, 3, 4, 5, 6, 7, 8, 9, 0xffff_ffff];
    let colour = Colour {
        ltc: [1, 2, 3, 4],
        graphics: [5, 6, 7, 8],
        format: 9,
        references: 0,
    };
    let request = Request::Colour(colour);
    assert_eq!(Request::colour(&params(&words)), Some(request));
    assert_eq!(Request::colour(&params(&words[..8])), None);
    let (value, format) = (1, 2);
    let depth = Request::Depth { value, format };
    assert_eq!(Request::depth(&params(&words[..3])), Some(depth));
    let stencil = Request::Stencil { value, format };
    assert_eq!(Request::stencil(&params(&words[..3])), Some(stencil));
    assert_eq!(Request::depth(&params(&words[..1])), None);
    assert_eq!(Request::stencil(&params(&words[..1])), None);

    let mut io = Counting::default();
    let mut tables = LOADED;
    let mut other = config();
    other.refused.restore = true;
    assert!(set(&mut io, &other, &mut tables, &request).is_err());
    assert!(release(&mut io, &other, &mut tables, false).is_err());
    // A provider without a scheduler: nothing is written.
    let status = set(&mut io, &config(), &mut tables, &stencil);
    assert_eq!((status, io.accesses), (Ok(NvStatus(0x56)), 0));
    assert_eq!(tables, LOADED);
}

/// The registers of a chip whose fast clear tables are empty. Reads and writes are recorded.
#[derive(Default)]
struct Registers {
    words: std::collections::BTreeMap<u32, u32>,
    accesses: Vec<(char, u32, u32)>,
}

impl Io for Registers {
    type Unavailable = ();
    fn read(&mut self, offset: u32) -> Result<u32, ()> {
        let value = self.words.get(&offset).copied().unwrap_or(0);
        self.accesses.push(('r', offset, value));
        Ok(value)
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), ()> {
        self.words.insert(offset, value);
        self.accesses.push(('w', offset, value));
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn timeout_check(&mut self, _line: u32) -> Result<NvStatus, ()> {
        panic!("graphics is idle")
    }
    fn yield_now(&mut self) -> Result<(), ()> {
        panic!("graphics is idle")
    }
    fn engine_busy(&mut self) -> Result<Result<bool, NvStatus>, ()> {
        // The runlist and the engine status word of graphics in the stock trace.
        for offset in [0x3080, 0x2640] {
            self.read(offset)?;
        }
        Ok(Ok(false))
    }
    fn idle_wait_trace(&mut self) -> Result<(), ()> {
        panic!("graphics is idle")
    }
    fn idle_timeout_dump(&mut self) -> Result<(), ()> {
        panic!("graphics is idle")
    }
    fn vbios_overrides(&mut self) -> Result<Result<Overrides, NvStatus>, ()> {
        panic!("not a ZBC service")
    }
    fn zbc_tables(&mut self, _argument: u32) -> Result<(), ()> {
        panic!("not a ZBC service")
    }
    fn lpwr_feature_supported(&mut self) -> Result<bool, ()> {
        Ok(false)
    }
}

#[test]
fn a_gtx_1070_gets_the_accesses_of_the_stock_driver() {
    let stock: Vec<(char, u32, u32)> = include_str!("memsys_zbc_gp104_vectors.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
        .map(|access| {
            let (offset, value) = access[1..].split_once(':').unwrap();
            let kind = access.chars().next().unwrap();
            (kind, hex(offset) as u32, hex(value) as u32)
        })
        .collect();
    let mut io = Registers::default();
    // The registers outside the tables hold what stock read from them.
    for &(kind, offset, value) in &stock {
        if kind == 'r' && [0x12006c, 0x400700, 0x3080, 0x2640, 0x409b00, 0x200].contains(&offset) {
            io.words.insert(offset, value);
        }
    }
    let mut tables = Tables::allocated();
    assert_eq!(run(&mut io, &config(), &mut tables, 0), Ok(NvStatus::OK));
    let first = io.accesses.iter().zip(&stock).position(|(a, b)| a != b);
    assert_eq!(first, None, "first difference");
    assert_eq!(io.accesses.len(), stock.len());
}

/// Requests and replies of stock 580.178.04 on a GeForce GTX 1070.
#[test]
fn default_table_entries_match_stock() {
    const ONE: u32 = 0x3f80_0000;
    let entry = |table: u32, index: u32| {
        let mut params = [0u8; 56];
        params[0x2c..0x30].copy_from_slice(&index.to_le_bytes());
        params[0x34..].copy_from_slice(&table.to_le_bytes());
        let status = table_entry(&LOADED, &mut params);
        let words = params.as_chunks::<4>().0;
        let words: Vec<u32> = words.iter().map(|word| u32::from_le_bytes(*word)).collect();
        assert_eq!([words[11], words[13]], [index, table]);
        (status, words[..11].to_vec(), words[12])
    };
    let colour = |ltc: u32, graphics: u32, format: u32| {
        let mut words = [ltc; 11];
        words[4..8].fill(graphics);
        words[8..].copy_from_slice(&[0, 0, format]);
        words.to_vec()
    };
    let scalar = |at: usize, value: u32| {
        let mut words = std::vec![0; 11];
        words[at] = value;
        words[10] = 1;
        words
    };
    let ok = NvStatus::OK;
    assert_eq!(entry(1, 1), (ok, colour(0, 0, 1), 1));
    assert_eq!(entry(1, 2), (ok, colour(u32::MAX, ONE, 2), 1));
    assert_eq!(entry(1, 3), (ok, colour(ONE, ONE, 4), 1));
    assert_eq!(entry(2, 1), (ok, scalar(8, 0), 1));
    assert_eq!(entry(2, 2), (ok, scalar(8, ONE), 1));
    assert_eq!(entry(3, 1), (ok, scalar(9, 0), 1));
    assert_eq!(entry(3, 2), (ok, scalar(9, 1), 1));
    assert_eq!(entry(3, 3), (ok, scalar(9, 0xff), 1));
    let empty = (ok, std::vec![0; 11], 0);
    for (table, first) in [(1, 4), (2, 3), (3, 4)] {
        for index in first..ENTRIES {
            assert_eq!(entry(table, index), empty, "{table} {index}");
        }
        assert_eq!(entry(table, 0).0, status::INVALID_ARGUMENT);
        assert_eq!(entry(table, ENTRIES).0, status::INVALID_ARGUMENT);
    }
    assert_eq!(entry(0, 1).0, status::INVALID_ARGUMENT);
    assert_eq!(entry(4, 1).0, status::INVALID_ARGUMENT);
    let short = table_entry(&LOADED, &mut [0; 52]);
    assert_eq!(short, status::INVALID_PARAM_STRUCT);
}
