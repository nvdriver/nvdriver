use super::*;

extern crate std;
use std::{vec, vec::Vec};

const TAIL: u32 = 0x3000;

struct Bus {
    tail: u32,
    frame: Vec<u8>,
    trace: Vec<(u8, u32, usize)>,
    tail_failure: bool,
}

impl DmemInitIo for Bus {
    fn read_tail(&mut self) -> Result<u32, NvStatus> {
        self.trace.push((0, self.tail, 0));
        Ok(self.tail)
    }

    fn read_dmem(&mut self, offset: u32, output: &mut [u8]) -> Result<(), NvStatus> {
        self.trace.push((1, offset, output.len()));
        let start = (offset - self.tail) as usize;
        output.copy_from_slice(&self.frame[start..start + output.len()]);
        Ok(())
    }

    fn publish_tail(&mut self, tail: u32) -> Result<(), NvStatus> {
        self.trace.push((2, tail, 0));
        if self.tail_failure {
            return Err(NvStatus(0x55));
        }
        Ok(())
    }
}

fn valid_bus() -> Bus {
    let mut frame = vec![0; 41];
    frame[0] = 0xf;
    frame[1] = 41;
    for (offset, value) in [
        (0x10, 32u16),
        (0x12, 48),
        (0x14, 64),
        (0x1c, 0x400),
        (0x1e, 128),
    ] {
        frame[HEADER + offset..HEADER + offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    Bus {
        tail: TAIL,
        frame,
        trace: Vec::new(),
        tail_failure: false,
    }
}

#[test]
fn validates_before_acknowledging_and_never_replays_an_uncertain_tail() {
    let mut receiver = Receiver::default();
    let mut scratch = [0; MAX_FRAME];
    let mut io = valid_bus();

    io.frame[1] = 3;
    assert_eq!(
        receiver.receive(&mut io, 0x4000, &mut scratch).err(),
        Some(Error::InvalidFrame)
    );
    assert_eq!(io.trace, [(0, TAIL, 0), (1, TAIL, 4)]);

    io.trace.clear();
    io.frame[1] = 41;
    io.frame[HEADER + 0x1c..HEADER + 0x1e].fill(0);
    assert_eq!(
        receiver.receive(&mut io, 0x4000, &mut scratch).err(),
        Some(Error::InvalidDmem)
    );
    assert_eq!(io.trace, [(0, TAIL, 0), (1, TAIL, 4), (1, TAIL + 4, 37)]);

    io = valid_bus();
    io.tail_failure = true;
    for _ in 0..2 {
        assert_eq!(
            receiver.receive(&mut io, 0x4000, &mut scratch).err(),
            Some(Error::TailUncertain(NvStatus(0x55)))
        );
    }
    assert_eq!(
        io.trace,
        [
            (0, TAIL, 0),
            (1, TAIL, 4),
            (1, TAIL + 4, 37),
            (2, TAIL + 44, 0)
        ]
    );
}

#[test]
#[ignore = "requires the original PMU INIT descriptor transcript"]
fn compare_original_pmu_init_descriptors() {
    let path = std::env::var_os("NV_RS_PMU_INIT_ORACLE").unwrap();
    let data = std::fs::read_to_string(path).unwrap();
    let mut count = 0;
    for row in data.lines() {
        let (frame, expected) = row.split_once(';').unwrap();
        let mut io = Bus {
            tail: TAIL,
            frame: (0..frame.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&frame[i..i + 2], 16).unwrap())
                .collect(),
            trace: Vec::new(),
            tail_failure: false,
        };
        let mut scratch = [0; MAX_FRAME];
        let mut state = Receiver::default();
        let init = state.receive(&mut io, 0x4000, &mut scratch).unwrap();
        let mut values = expected
            .split_whitespace()
            .map(|field| u32::from_str_radix(field, 16).unwrap());
        for queue in init.queues {
            let fields = [
                u32::from(queue.index),
                u32::from(queue.physical_index),
                queue.offset,
                queue.bytes,
            ];
            for field in fields {
                assert_eq!(Some(field), values.next());
            }
        }
        assert_eq!(
            Some(init.command_memory.largest_free_bytes()),
            values.next()
        );
        assert_eq!(None, values.next());
        assert_eq!(init.falcon_value, 0x1234);
        assert_eq!(
            io.trace,
            [
                (0, TAIL, 0),
                (1, TAIL, 4),
                (1, TAIL + 4, 56),
                (2, TAIL + 60, 0)
            ]
        );
        assert_eq!(
            state.receive(&mut io, 0x4000, &mut scratch).err(),
            Some(Error::AlreadyReceived)
        );
        count += 1;
    }
    assert_eq!(count, 36);
}

/// The first message of the GM107 program in a recording of a stock start (580.178.04, GTX 750 Ti).
#[test]
fn accepts_the_recorded_gm107_message() {
    let words = [
        0x3c0f_u32,
        0xf00,
        0x38_0000,
        0,
        0x17d4_0ee0,
        0x80_0080,
        0x80,
        0x5680,
        0x800_5800,
        0xeb4,
        0,
        0,
        0,
        0,
        0,
    ];
    let mut io = Bus {
        tail: 0x5780,
        frame: words.iter().flat_map(|word| word.to_le_bytes()).collect(),
        trace: Vec::new(),
        tail_failure: false,
    };
    let init = Receiver::default()
        .receive(&mut io, 0x6000, &mut [0; MAX_FRAME])
        .unwrap_or_else(|error| panic!("{error:?}"));
    // Stock reads the tail, the header and the rest, and then moves the tail to the end.
    assert_eq!(
        io.trace,
        [
            (0, 0x5780, 0),
            (1, 0x5780, 4),
            (1, 0x5784, 56),
            (2, 0x57bc, 0)
        ]
    );
    // The first command of stock is in queue 1 at 0x5700, its payload in the command memory at 0x5800.
    let queues = init.queues.map(|queue| (queue.offset, queue.bytes));
    assert_eq!(queues, [(0x5680, 0x80), (0x5700, 0x80), (0x5780, 0x80)]);
    assert_eq!(init.falcon_value, 0xeb4);
}
