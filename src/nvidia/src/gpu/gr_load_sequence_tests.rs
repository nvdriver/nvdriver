extern crate std;
use super::*;
use crate::gpu::firmware_pack::Pack;
use crate::gpu::firmware_unpack::{self, Limits, Workspace};
use crate::gpu::gr_netlist::{self, Netlist};
use std::{string::String, string::ToString, vec, vec::Vec};

const NETLIST: u32 = 0x1148528;
pub(crate) const FIRST_LINE: usize = 156720;
pub(crate) const LAST_LINE: usize = 158348;
/// Lines of the traced run that belong to services of this module.
const ZBC_LINES: usize = 527; // 157715-158241, MemorySystem+fa8
pub(crate) const CLOCK_GATING_LINES: usize = 104; // 158245-158348, _nv033505rm

pub(crate) fn hex(text: &str) -> u64 {
    u64::from_str_radix(text, 16).unwrap()
}

pub(crate) fn words(text: &str) -> Vec<u64> {
    text.split_whitespace().map(hex).collect()
}

/// The sw_non_ctx_load region of the netlist record in the container.
pub(crate) fn non_ctx_load() -> Vec<u8> {
    let container =
        std::fs::read(std::env::var_os("NV_RS_GV100_FIRMWARE").expect("extract the container"))
            .unwrap();
    let pack = Pack::parse(&container).unwrap();
    let record = pack.descriptor(NETLIST).unwrap();
    let bytes = record.header.decoded_size as usize;
    let mut netlist = vec![0u8; bytes];
    let mut workspace = Workspace::new();
    firmware_unpack::unpack(
        record.header,
        record.stored,
        &mut netlist,
        &mut workspace,
        Limits {
            max_output: bytes,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .map_err(|failure| failure.kind)
    .unwrap();
    let parsed = Netlist::parse(
        &netlist,
        gr_netlist::Limits {
            max_bytes: bytes,
            max_regions: 4096,
        },
    )
    .unwrap();
    let region = parsed.get(6).unwrap().bytes.to_vec();
    assert_eq!(region.len(), 338 * 8);
    region
}

pub(crate) struct Row {
    pub(crate) flags: u32,
    pub(crate) done_mask: u32,
    pub(crate) gpcs: Vec<Gpc>,
    pub(crate) tile_map: Vec<u8>,
    pub(crate) scalar: Scalars,
    pub(crate) status: u32,
    pub(crate) outputs: Vec<u64>,
    pub(crate) events: String,
}

pub(crate) struct Scalars {
    gpu: Vec<u64>,
    gr: Vec<u64>,
    words: Vec<u64>,
    grinfo: Vec<u64>,
    tile_words: u32,
    buffers: [Buffer; 2],
    properties: [u8; 10],
    objects: Vec<u64>,
}

pub(crate) fn row(fields: &[&str]) -> Row {
    let words_3 = words(fields[3]);
    let buffers: Vec<Buffer> = fields[8]
        .split_whitespace()
        .map(|text| {
            let parts: Vec<u64> = text.split(':').map(hex).collect();
            Buffer {
                address: parts[0],
                target: parts[1] as u8,
                flag: parts[2] as u32,
                size: parts[3],
            }
        })
        .collect();
    let properties: Vec<u8> = words(fields[9]).iter().map(|&value| value as u8).collect();
    Row {
        flags: hex(fields[0]) as u32,
        done_mask: words_3[3] as u32,
        gpcs: fields[5]
            .split_whitespace()
            .map(|text| {
                let parts: Vec<u64> = text.split(':').map(hex).collect();
                Gpc {
                    tpc_count: parts[0] as u32,
                    word_4: parts[1] as u32,
                    ppc_count: parts[2] as u32,
                    graphics_tpc_count: parts[3] as u32,
                }
            })
            .collect(),
        tile_map: (0..fields[6].len() / 2)
            .map(|index| hex(&fields[6][2 * index..2 * index + 2]) as u8)
            .collect(),
        scalar: Scalars {
            gpu: words(fields[1]),
            gr: words(fields[2]),
            words: words_3,
            grinfo: words(fields[4]),
            tile_words: hex(fields[7]) as u32,
            buffers: [buffers[0], buffers[1]],
            properties: properties.try_into().unwrap(),
            objects: words(fields[10]),
        },
        status: hex(fields[11]) as u32,
        outputs: words(fields[12]),
        events: fields[13].to_string(),
    }
}

pub(crate) fn inputs<'a>(row: &'a Row, list: &'a [u8]) -> Inputs<'a> {
    let scalar = &row.scalar;
    let flag = |values: &Vec<u64>, index: usize| values[index] != 0;
    Inputs {
        gpu_911: flag(&scalar.gpu, 0),
        gpu_52fc: flag(&scalar.gpu, 1),
        gpu_915: flag(&scalar.gpu, 5),
        gpu_917: flag(&scalar.gpu, 6),
        gpu_918: flag(&scalar.gpu, 7),
        gpu_919: flag(&scalar.gpu, 8),
        gpu_926: flag(&scalar.gpu, 9),
        three_d: flag(&scalar.gr, 0),
        gr_15a2: flag(&scalar.gr, 1),
        gr_50: flag(&scalar.gr, 6),
        base_38: scalar.words[0] as u32,
        gr_188c: scalar.words[1] as u32,
        grinfo_528: scalar.grinfo[0] as u32,
        grinfo_544: scalar.grinfo[1] as u32,
        grinfo_548: scalar.grinfo[2] as u32,
        grinfo_554: scalar.grinfo[3] as u32,
        grinfo_55c: scalar.grinfo[4] as u32,
        gpcs: &row.gpcs,
        tile_map: &row.tile_map,
        tile_words: scalar.tile_words,
        buffers: scalar.buffers,
        grmgr_28b: scalar.properties,
        mc_present: flag(&scalar.objects, 0),
        lpwr_present: flag(&scalar.objects, 1),
        lpwr_272: flag(&scalar.objects, 2),
        lpwr_11c0_present: true,
        non_ctx_load: list,
        refused: Refused {
            gpu_90e: flag(&scalar.gpu, 2),
            gpu_e00: flag(&scalar.gpu, 3),
            fecs_running: flag(&scalar.words, 2),
            gr_15c9_clear: !flag(&scalar.gr, 2),
            gr_15ca: flag(&scalar.gr, 3),
            gr_15e5: flag(&scalar.gr, 4),
            gr_18d4: flag(&scalar.gr, 5),
            ..Refused::default()
        },
    }
}

/// Replays the events of one oracle row: every access must be the next token.
pub(crate) struct Replay<'a> {
    pub(crate) tokens: Vec<&'a str>,
    pub(crate) at: usize,
    pub(crate) line: usize,
}

impl Replay<'_> {
    fn next(&mut self, kind: &str) -> Vec<u64> {
        let token = *self
            .tokens
            .get(self.at)
            .unwrap_or_else(|| panic!("row {}: {kind} after the last original event", self.line));
        let (found, rest) = token.split_once(':').unwrap_or((token, ""));
        assert_eq!(
            found, kind,
            "row {} event {}: original {token}",
            self.line, self.at
        );
        self.at += 1;
        rest.split(':')
            .filter(|part| !part.is_empty())
            .map(hex)
            .collect()
    }
}

impl Io for Replay<'_> {
    type Unavailable = ();
    fn read(&mut self, offset: u32) -> Result<u32, ()> {
        let fields = self.next("r");
        assert_eq!(
            fields[0],
            u64::from(offset),
            "row {} event {}",
            self.line,
            self.at
        );
        Ok(fields[1] as u32)
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), ()> {
        let fields = self.next("w");
        assert_eq!(
            (fields[0], fields[1]),
            (u64::from(offset), u64::from(value)),
            "row {} event {}",
            self.line,
            self.at
        );
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<(), ()> {
        self.next("ts");
        Ok(())
    }
    fn timeout_check(&mut self, line: u32) -> Result<NvStatus, ()> {
        let fields = self.next("tc");
        assert_eq!(fields[0], u64::from(line), "row {}", self.line);
        Ok(NvStatus(fields[1] as u32))
    }
    fn yield_now(&mut self) -> Result<(), ()> {
        self.next("y");
        Ok(())
    }
    fn engine_busy(&mut self) -> Result<Result<bool, NvStatus>, ()> {
        let fields = self.next("busy");
        Ok(if fields[0] == 0 {
            Ok(fields[1] != 0)
        } else {
            Err(NvStatus(fields[0] as u32))
        })
    }
    fn idle_wait_trace(&mut self) -> Result<(), ()> {
        self.next("wt");
        Ok(())
    }
    fn idle_timeout_dump(&mut self) -> Result<(), ()> {
        self.next("dump");
        Ok(())
    }
    fn vbios_overrides(&mut self) -> Result<Result<Overrides, NvStatus>, ()> {
        let fields = self.next("vb");
        Ok(if fields[0] == 0 {
            Ok(Overrides {
                version: fields[1] as u32,
                count: fields[2] as u32,
            })
        } else {
            Err(NvStatus(fields[0] as u32))
        })
    }
    fn zbc_tables(&mut self, argument: u32) -> Result<(), ()> {
        assert_eq!(self.next("zbc")[0], u64::from(argument));
        Ok(())
    }
    fn lpwr_feature_supported(&mut self) -> Result<bool, ()> {
        Ok(self.next("lp")[0] != 0)
    }
    fn schedule_graphics(&mut self, run: bool) -> Result<NvStatus, ()> {
        let kind = if run { "start" } else { "stop" };
        Ok(NvStatus(self.next(kind)[0] as u32))
    }
}

impl LoadIo for Replay<'_> {
    fn report_init_error(&mut self, _status: NvStatus) -> Result<(), ()> {
        Ok(()) // the oracle rows omit log and assertion events
    }
    fn fecs_027641(&mut self) -> Result<(), ()> {
        self.next("f641");
        Ok(())
    }
    fn gpccs_method_80(&mut self) -> Result<(), ()> {
        self.next("g80");
        Ok(())
    }
    fn clock_gating_033505(&mut self) -> Result<(), ()> {
        self.next("cg");
        Ok(())
    }
}

pub(crate) fn feature_bytes(outputs: &Outputs) -> Vec<u64> {
    outputs
        .features
        .iter()
        .flat_map(|feature| [feature.wanted, feature.done, feature.allowed])
        .map(u64::from)
        .collect()
}

fn oracle() -> String {
    std::fs::read_to_string(
        std::env::var_os("NV_RS_GRAPHICS_LOAD_ORACLE").expect("generate the oracle first"),
    )
    .unwrap()
}

#[test]
#[ignore = "requires the hash-pinned original Graphics load oracle and the container"]
fn compare_original_graphics_load() {
    let oracle = oracle();
    let list = non_ctx_load();
    let (mut init, mut state_load, mut failed) = (0usize, 0usize, 0usize);
    for (number, line) in oracle.lines().enumerate() {
        let (kind, rest) = line.split_once(';').unwrap();
        let fields: Vec<&str> = rest.split(';').collect();
        match kind {
            "T" => {
                // The divisor words at _nv053876rm.
                for (index, value) in words(fields[0]).iter().enumerate() {
                    let total = index as u32 + 1;
                    assert_eq!(*value, u64::from((1u32 << 23).div_ceil(total)));
                }
            }
            "V" => (),
            "I" | "S" => {
                let row = row(&fields);
                let inputs = inputs(&row, &list);
                let mut io = Replay {
                    tokens: row.events.split_whitespace().collect(),
                    at: 0,
                    line: number + 1,
                };
                let (status, outputs, loaded) = if kind == "I" {
                    let completion = run(&mut io, &inputs).unwrap();
                    init += 1;
                    failed += usize::from(completion.status != NvStatus::OK);
                    (completion.status.0, completion.outputs, None)
                } else {
                    state_load += 1;
                    match load(&mut io, &inputs, row.flags, row.done_mask & 1 != 0).unwrap() {
                        Some(loaded) => (0, loaded.outputs, Some(loaded)),
                        None => (0, Outputs::default(), None),
                    }
                };
                assert_eq!(
                    io.at,
                    io.tokens.len(),
                    "row {}: original events left",
                    number + 1
                );
                assert_eq!(status, row.status, "row {}", number + 1);
                if kind == "I" || loaded.is_some() {
                    assert_eq!(
                        feature_bytes(&outputs),
                        row.outputs[..15],
                        "row {}",
                        number + 1
                    );
                    assert_eq!(
                        [
                            u64::from(outputs.kgr_1a9),
                            u64::from(outputs.grinfo_608),
                            u64::from(outputs.grinfo_614)
                        ],
                        row.outputs[15..18],
                        "row {}",
                        number + 1
                    );
                }
                if kind == "S" {
                    let (gr_1620, gr_1591) = loaded
                        .map(|loaded| (loaded.gr_1620, loaded.gr_1591))
                        .unwrap_or((false, false));
                    assert_eq!(
                        [u64::from(gr_1620), u64::from(gr_1591)],
                        row.outputs[19..21],
                        "row {}",
                        number + 1
                    );
                }
            }
            other => panic!("row kind {other}"),
        }
    }
    assert!(
        init >= 400 && state_load >= 20 && failed >= 5,
        "{init} {state_load} {failed}"
    );
}

/// The physical transcript as the register side; services consume the lines
/// the original spent inside them.
pub(crate) struct Physical<'a> {
    pub(crate) lines: Vec<&'a str>,
    pub(crate) at: usize,
}

impl Physical<'_> {
    fn access(&mut self, kind: &str, offset: u32) -> u32 {
        let line = self.lines[self.at];
        let mut parts = line.split_whitespace();
        let found = (
            parts.next().unwrap(),
            hex(parts.next().unwrap()) as u32,
            hex(parts.next().unwrap().trim_start_matches("0x")) as u32,
        );
        assert_eq!(
            (found.0, found.1),
            (kind, offset),
            "transcript line {}: {line}",
            FIRST_LINE + self.at
        );
        self.at += 1;
        found.2
    }
}

impl Io for Physical<'_> {
    type Unavailable = ();
    fn read(&mut self, offset: u32) -> Result<u32, ()> {
        Ok(self.access("R", offset))
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), ()> {
        let line = FIRST_LINE + self.at;
        assert_eq!(self.access("W", offset), value, "transcript line {line}");
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn timeout_check(&mut self, _line: u32) -> Result<NvStatus, ()> {
        panic!("the traced run never waited")
    }
    fn yield_now(&mut self) -> Result<(), ()> {
        panic!("the traced run never waited")
    }
    fn engine_busy(&mut self) -> Result<Result<bool, NvStatus>, ()> {
        // _nv027871rm read the PBDMA and engine status words; the answer is
        // not used because 0x409b00 reads with bit 31 clear.
        self.access("R", 0x3080);
        self.access("R", 0x2640);
        Ok(Ok(false))
    }
    fn idle_wait_trace(&mut self) -> Result<(), ()> {
        panic!("the traced run never waited")
    }
    fn idle_timeout_dump(&mut self) -> Result<(), ()> {
        panic!("the traced run never waited")
    }
    fn vbios_overrides(&mut self) -> Result<Result<Overrides, NvStatus>, ()> {
        Ok(Err(GENERIC)) // no override write is in the transcript
    }
    fn zbc_tables(&mut self, argument: u32) -> Result<(), ()> {
        assert_eq!(argument, 0);
        assert_eq!(FIRST_LINE + self.at, 157715);
        assert!(self.lines[self.at].starts_with("R 12006c "));
        self.at += ZBC_LINES;
        Ok(())
    }
    fn lpwr_feature_supported(&mut self) -> Result<bool, ()> {
        Ok(false)
    }
}

impl LoadIo for Physical<'_> {
    fn report_init_error(&mut self, status: NvStatus) -> Result<(), ()> {
        panic!("the traced load succeeded, not {status:?}")
    }
    fn fecs_027641(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn gpccs_method_80(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn clock_gating_033505(&mut self) -> Result<(), ()> {
        assert_eq!(FIRST_LINE + self.at, 158245);
        assert!(self.lines[self.at].starts_with("R 000200 "));
        self.at += CLOCK_GATING_LINES;
        Ok(())
    }
}

#[test]
#[ignore = "requires the oracle, the container and the physical transcript"]
fn traced_read_values_reproduce_the_physical_transcript() {
    let oracle = oracle();
    let list = non_ctx_load();
    // The state of the traced V100 as the original preparation leaves it.
    let first = oracle.lines().find(|line| line.starts_with("S;")).unwrap();
    let fields: Vec<&str> = first.split(';').skip(1).collect();
    let row = row(&fields);
    assert_eq!((row.flags, row.done_mask), (0, 0));
    let inputs = inputs(&row, &list);
    let transcript = std::fs::read_to_string(
        std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("path of b3-bar0.txt"),
    )
    .unwrap();
    let lines: Vec<&str> = transcript
        .lines()
        .skip(FIRST_LINE - 1)
        .take(LAST_LINE - FIRST_LINE + 1)
        .collect();
    assert_eq!(lines.len(), 1629);
    // The clock-gating pass repeats the writes of Graphics PreInitLocked.
    let pre_init: Vec<&str> = transcript.lines().skip(37608).take(104).collect();
    for (early, late) in pre_init.iter().zip(&lines[1629 - 104..]) {
        let early: Vec<&str> = early.split_whitespace().take(3).collect();
        let late: Vec<&str> = late.split_whitespace().take(3).collect();
        assert_eq!(early, late);
    }
    let mut io = Physical { lines, at: 0 };
    let loaded = load(&mut io, &inputs, 0, false).unwrap().unwrap();
    assert_eq!(io.at, io.lines.len());
    assert_eq!(loaded.status, NvStatus::OK);
    assert!(loaded.gr_1591 && loaded.gr_1620);
    assert_eq!(
        feature_bytes(&loaded.outputs),
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0]
    );
    assert_eq!(loaded.outputs.grinfo_608, 0x40);
}

/// Counts accesses and answers every read with zero.
#[derive(Default)]
struct Counting {
    accesses: usize,
    lpwr: bool,
    overrides: Option<Overrides>,
}

impl Io for Counting {
    type Unavailable = ();
    fn read(&mut self, _offset: u32) -> Result<u32, ()> {
        self.accesses += 1;
        Ok(0)
    }
    fn write(&mut self, _offset: u32, _value: u32) -> Result<(), ()> {
        self.accesses += 1;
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
        Ok(Ok(false))
    }
    fn idle_wait_trace(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn idle_timeout_dump(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn vbios_overrides(&mut self) -> Result<Result<Overrides, NvStatus>, ()> {
        Ok(self.overrides.ok_or(GENERIC))
    }
    fn zbc_tables(&mut self, _argument: u32) -> Result<(), ()> {
        Ok(())
    }
    fn lpwr_feature_supported(&mut self) -> Result<bool, ()> {
        Ok(self.lpwr)
    }
}

impl LoadIo for Counting {
    fn report_init_error(&mut self, _status: NvStatus) -> Result<(), ()> {
        Ok(())
    }
    fn fecs_027641(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn gpccs_method_80(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn clock_gating_033505(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

const GPCS: [Gpc; 2] = [Gpc {
    tpc_count: 2,
    word_4: 4,
    ppc_count: 1,
    graphics_tpc_count: 2,
}; 2];

fn small<'a>(three_d: bool) -> Inputs<'a> {
    let buffer = Buffer {
        address: 0x1000,
        target: 0,
        flag: 0,
        size: 0x10000,
    };
    Inputs {
        gpu_911: true,
        gpu_52fc: false,
        gpu_915: true,
        gpu_917: false,
        gpu_918: false,
        gpu_919: false,
        gpu_926: false,
        three_d,
        gr_15a2: true,
        gr_50: false,
        base_38: 0xffff_ffff,
        gr_188c: 0x400,
        grinfo_528: 0,
        grinfo_544: 3,
        grinfo_548: 2,
        grinfo_554: 4,
        grinfo_55c: 4,
        gpcs: &GPCS,
        tile_map: &[0, 1, 0, 1],
        tile_words: 1,
        buffers: [buffer; 2],
        grmgr_28b: [0, 1, 0, 1, 0, 1, 0, 1, 0, 0],
        mc_present: true,
        lpwr_present: true,
        lpwr_272: true,
        lpwr_11c0_present: true,
        non_ctx_load: &[0x80, 0, 0x40, 0, 1, 0, 0, 0],
        refused: Refused::default(),
    }
}

#[test]
fn refused_inputs_touch_nothing() {
    let cases: [fn(&mut Inputs<'_>); 8] = [
        |inputs| inputs.refused.gpu_90e = true,
        |inputs| inputs.refused.fecs_running = true,
        |inputs| inputs.refused.mig_in_use = true,
        |inputs| inputs.refused.gr_15c9_clear = true,
        |inputs| inputs.gpcs = &[],
        |inputs| inputs.grinfo_548 = 3,
        |inputs| inputs.tile_map = &[0],
        |inputs| inputs.non_ctx_load = &[0; 7],
    ];
    for change in cases {
        let mut inputs = small(true);
        change(&mut inputs);
        let mut io = Counting::default();
        assert!(matches!(run(&mut io, &inputs), Err(Error::Unsupported(_))));
        assert!(matches!(
            load(&mut io, &inputs, 0, false),
            Err(Error::Unsupported(_))
        ));
        assert_eq!(io.accesses, 0);
    }
    let mut io = Counting::default();
    assert_eq!(
        load(&mut io, &small(true), 4, false),
        Err(Error::Unsupported("load flag 4 (_nv033468rm)"))
    );
    assert_eq!(load(&mut io, &small(true), 0, true), Ok(None));
    assert_eq!(io.accesses, 0);
}

#[test]
fn unreproduced_branches_end_the_sequence_with_an_error() {
    let mut io = Counting {
        lpwr: true,
        ..Counting::default()
    };
    assert_eq!(
        run(&mut io, &small(true)),
        Err(Error::Unsupported("LPWR path of _nv033722rm"))
    );
    // Without the 3D byte the original does not reach _nv033722rm.
    assert_eq!(run(&mut io, &small(false)).unwrap().status, NvStatus::OK);
    let mut io = Counting {
        overrides: Some(Overrides {
            version: 0x20,
            count: 1,
        }),
        ..Counting::default()
    };
    assert_eq!(
        run(&mut io, &small(true)),
        Err(Error::Unsupported("VBIOS register override entries"))
    );
    io.overrides = Some(Overrides {
        version: 0x1f,
        count: 1,
    });
    assert_eq!(run(&mut io, &small(true)).unwrap().status, NvStatus::OK);
}

#[test]
fn the_class_enable_byte_removes_writes_only() {
    let mut with = Counting::default();
    let mut without = Counting::default();
    let full = load(&mut with, &small(true), 0, false).unwrap().unwrap();
    let compute = load(&mut without, &small(false), 0, false)
        .unwrap()
        .unwrap();
    assert_eq!((full.status, compute.status), (NvStatus::OK, NvStatus::OK));
    assert!(full.gr_1591 && compute.gr_1591);
    assert!(without.accesses < with.accesses);
    // The feature steps and their results do not depend on the byte.
    assert_eq!(full.outputs, compute.outputs);
}
