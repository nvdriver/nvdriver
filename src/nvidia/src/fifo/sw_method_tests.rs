use super::*;
extern crate std;
use std::{collections::BTreeMap, vec, vec::Vec};

const INTR_0: u32 = 0x4_0108;
const CHANNEL: u32 = 0x4_0120;
const METHOD: u32 = 0x4_00c0;

#[derive(Default)]
struct Registers {
    words: BTreeMap<u32, u32>,
    writes: Vec<(u32, u32)>,
}

impl Registers {
    /// PBDMA `pbdma` with `pending` interrupts, a method of channel 0x5003 and these (method, data) words.
    fn new(pbdma: u32, pending: u32, slots: [(u32, u32); 4]) -> Self {
        let base = pbdma * 0x2000;
        let mut words = BTreeMap::from([(INTR_0 + base, pending), (CHANNEL + base, 0x5003)]);
        for (at, (method, data)) in (METHOD + base..).step_by(8).zip(slots) {
            words.extend([(at, method), (at + 4, data)]);
        }
        Self {
            words,
            writes: vec![],
        }
    }
}

impl RegisterIo for Registers {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        Ok(self.words[&offset])
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        Ok(())
    }
}

fn method(subchannel: u8, address: u16, data: u32) -> Method {
    Method {
        subchannel,
        address,
        data,
    }
}

/// The words are from a GTX 1070 on which nothing handled them [O]: OpenGL's notifier address for its first software
/// object, then the next one's.
#[test]
fn a_stopped_pbdma_gives_its_software_methods_and_goes_on() {
    let slots = [
        (0x8006_0105, 0),
        (0x8006_0109, 0x0412_0160),
        (0x8006_0105, 0),
        (0x0000_0000, 0xdead_beef),
    ];
    let mut io = Registers::new(1, 0x0080_0000, slots);
    let batch = take(&mut io, 1).unwrap().unwrap();
    assert_eq!(batch.channel, 3);
    let methods: Vec<_> = batch.methods().collect();
    assert_eq!(
        methods,
        [
            method(6, 0x104, 0),
            method(6, 0x108, 0x0412_0160),
            method(6, 0x104, 0)
        ]
    );
    // A NOP over each of them, and only then the interrupt.
    let nop = 0x8040_0008;
    assert_eq!(
        io.writes,
        [
            (0x4_20c0, nop),
            (0x4_20c4, 0),
            (0x4_20c8, nop),
            (0x4_20cc, 0),
            (0x4_20d0, nop),
            (0x4_20d4, 0),
            (0x4_2108, 0x0080_0000),
        ]
    );
}

#[test]
fn methods_for_an_engine_stay_and_a_host_method_ends_the_pass() {
    let taken = |slots| {
        let mut io = Registers::new(0, 0x0081_0000, slots);
        let batch = take(&mut io, 0).unwrap().unwrap();
        // Other interrupts stay pending.
        assert_eq!(io.writes.last(), Some(&(INTR_0, 0x0080_0000)));
        batch.methods().collect::<Vec<_>>()
    };
    let software = |address: u32| (0x8005_0000 | address, 1);
    let engine = |address: u32| (0x8000_0000 | address, 2);
    // Behind a method of subchannel 0, up to the SET_OBJECT there.
    assert_eq!(
        taken([software(0), engine(0x200), software(0x100), engine(0)]),
        [method(5, 0, 1), method(5, 0x100, 1)]
    );
    assert_eq!(
        taken([software(0x100), engine(0), software(0x100), software(0x100)]).len(),
        1
    );
    // A host method is one on every subchannel.
    assert_eq!(
        taken([
            software(0x100),
            software(0x80),
            software(0x100),
            software(0x100)
        ])
        .len(),
        1
    );
    assert_eq!(
        taken([software(0x84), engine(4), software(0x100), software(0x100)]).len(),
        1
    );
}

#[test]
fn a_pbdma_without_the_interrupt_is_left_alone() {
    let software = [(0x8005_0100, 0); 4];
    for pending in [0, 0x2000_0001, 0xbadf_1100, u32::MAX] {
        let mut io = Registers::new(0, pending, software);
        assert_eq!(take(&mut io, 0), Ok(None));
        assert!(io.writes.is_empty());
    }
}

#[test]
fn the_backlog_keeps_the_order_and_forgets_a_channel_that_is_gone() {
    let batch = |channel: u32| Batch::of(channel, &[method(5, 0x100, channel)]);
    let mut backlog = Backlog::new();
    for round in 0..3 {
        for channel in 0..Backlog::ROOM as u32 {
            assert!(!backlog.is_full());
            backlog.push(batch(round + channel));
        }
        assert!(backlog.is_full());
        backlog.push(batch(99));
        backlog.drop_channel(round + 1);
        for channel in 0..Backlog::ROOM as u32 {
            let taken = backlog.pop().unwrap();
            let methods: Vec<_> = taken.methods().map(|method| method.data).collect();
            if channel == 1 {
                assert!(methods.is_empty());
            } else {
                assert_eq!(methods, [round + channel]);
            }
        }
        assert_eq!(backlog.pop(), None);
        backlog.push(batch(0));
        assert_eq!(backlog.pop(), Some(batch(0)));
    }
}
