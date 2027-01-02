use super::*;
extern crate std;
use super::super::gr_golden::TIMEOUT;
use std::collections::BTreeMap;
use std::vec::Vec;

/// `GR_ACTIVITY_PENDING` as `gp100_gr_init::wait_quiet` polls it.
const ACTIVITY: u32 = 0x40_060c;

#[derive(Default)]
struct Gr {
    writes: Vec<(u32, u32)>,
    registers: BTreeMap<u32, u32>,
    busy: bool,
}

impl Gr {
    /// A Quadro M2000M as it reads after a GR reset: two FBPs (BAR0 reads of the card).
    fn m2000m() -> Self {
        Self::with_fbps(2)
    }

    fn with_fbps(fbps: u32) -> Self {
        let registers = BTreeMap::from([
            (FIFO_ACCESS, 0x0001_0001),
            (FBP_COUNT, fbps),
            (0x40_8850, 0x0000_1230),
            (0x40_8958, 0x0000_5670),
        ]);
        Self {
            writes: Vec::new(),
            registers,
            busy: false,
        }
    }

    fn last(&self, register: u32) -> Option<u32> {
        let mut writes = self.writes.iter().rev();
        writes
            .find(|write| write.0 == register)
            .map(|write| write.1)
    }
}

impl Io for Gr {
    fn read32(&mut self, offset: u32) -> u32 {
        if offset == ACTIVITY && self.busy {
            return 1;
        }
        self.registers.get(&offset).copied().unwrap_or(0)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.writes.push((offset, value));
        self.registers.insert(offset, value);
    }
    fn delay_us(&mut self, _us: u32) {}
}

fn sw_nonctx(records: &[(u32, u32)]) -> Vec<u8> {
    records
        .iter()
        .flat_map(|&(register, value)| [register.to_le_bytes(), value.to_le_bytes()])
        .flatten()
        .collect()
}

#[test]
fn init_runs_in_stocks_order() {
    let mut gr = Gr::m2000m();
    let list = sw_nonctx(&[(0x40_0080, 0x0030_03c2), (0x41_bfd4, 0x0080_0000)]);
    let setup = init(&mut gr, &list).unwrap();
    assert_eq!(
        setup,
        Setup {
            fbps: 2,
            records: 2
        }
    );
    assert_eq!(setup.note(), 0x0002_0002);
    assert_eq!(
        gr.writes,
        [
            (FIFO_ACCESS, 0),
            (0x40_0080, 0x0030_03c2),
            (0x41_bfd4, 0x0080_0000),
            (0x41_88ac, 2),
            (0x40_8850, 0x1232),
            (0x40_8958, 0x5672),
            (FIFO_ACCESS, FIFO_ACCESS_ENABLE),
        ]
    );
}

#[test]
fn the_fbp_count_keeps_five_bits_and_the_nibbles_four() {
    let mut gr = Gr::with_fbps(0xffff_fff1);
    let setup = init(&mut gr, &sw_nonctx(&[(0x40_0080, 1)])).unwrap();
    assert_eq!(setup.fbps, 0x11);
    assert_eq!(gr.last(0x41_88ac), Some(0x11));
    assert_eq!(gr.last(0x40_8850), Some(0x1231));
    assert_eq!(gr.last(0x40_8958), Some(0x5671));
}

#[test]
fn a_bad_list_is_refused_before_any_write() {
    for list in [
        Vec::new(),
        sw_nonctx(&[(FIFO_ACCESS, 0x0001_0001)]),
        sw_nonctx(&[(0x50_2608, 0)]),
        sw_nonctx(&[(0x40_0081, 0)]),
        std::vec![0; 12],
    ] {
        let mut gr = Gr::m2000m();
        assert_eq!(init(&mut gr, &list), Err(NvStatus::INVALID_ARGUMENT));
        assert!(gr.writes.is_empty());
    }
}

#[test]
fn a_busy_engine_restores_fifo_access() {
    let mut gr = Gr::m2000m();
    gr.busy = true;
    assert_eq!(init(&mut gr, &sw_nonctx(&[(0x40_0080, 1)])), Err(TIMEOUT));
    assert_eq!(gr.last(FIFO_ACCESS), Some(0x0001_0001));
    assert_eq!(gr.last(0x41_88ac), None);
}

#[test]
fn a_pri_error_on_the_fbp_count_restores_fifo_access() {
    let mut gr = Gr::with_fbps(0xbadf_5040);
    assert_eq!(init(&mut gr, &sw_nonctx(&[(0x40_0080, 1)])), Err(TIMEOUT));
    assert_eq!(gr.last(FIFO_ACCESS), Some(0x0001_0001));
    assert_eq!(gr.last(0x41_88ac), None);
}
