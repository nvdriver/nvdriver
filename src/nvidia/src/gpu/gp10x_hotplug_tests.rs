use super::*;
use crate::gpu::evo_v0205::gop_tests::zotac_1070_pascal_topology;
use nv_rs_abi::NvStatus;

/// The registers of the plug events, which a written 1 clears, and those of the GPIO lines.
pub(crate) struct Events {
    pub(crate) recorded: [u32; RECORDS.len()],
    /// The register word of every GPIO line: `0x5000` with nothing plugged in, `0x1000` with a monitor, as stock read
    /// them (trace lines 115641 to 115673).
    pub(crate) lines: [u32; 32],
    /// A register that answers with an error word.
    pub(crate) dead: Option<u32>,
    pub(crate) writes: std::vec::Vec<(u32, u32)>,
}

extern crate std;

impl Events {
    pub(crate) fn new() -> Self {
        Self {
            recorded: [0; RECORDS.len()],
            lines: [0x5000; 32],
            dead: None,
            writes: std::vec::Vec::new(),
        }
    }

    /// `true` for the registers that answer here.
    pub(crate) fn owns(offset: u32) -> bool {
        RECORDS.contains(&offset) || (GPIO_LINE_BASE..GPIO_LINE_BASE + 4 * 32).contains(&offset)
    }
}

impl RegisterIo for Events {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.dead == Some(offset) {
            return Ok(0xbadf_1100);
        }
        if let Some(i) = RECORDS.iter().position(|r| *r == offset) {
            return Ok(self.recorded[i]);
        }
        assert!(Self::owns(offset), "read {offset:#x}");
        Ok(self.lines[((offset - GPIO_LINE_BASE) / 4) as usize])
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        let i = RECORDS
            .iter()
            .position(|r| *r == offset)
            .unwrap_or_else(|| panic!("write {offset:#x}"));
        self.recorded[i] &= !value;
        self.writes.push((offset, value));
        Ok(())
    }
}

/// A GTX 1070 with a DVI connector (output 0), three DisplayPort ones (1 and 2, 3 and 4, 6 and 7, each DP and TMDS)
/// and an HDMI one (5).
fn board() -> BoardDisplayInfo {
    zotac_1070_pascal_topology().board
}

#[test]
fn the_lines_of_the_board_are_the_ones_stock_enables() {
    let board = board();
    let mut all = [0u32; RECORDS.len()];
    for idx in 0..board.outputs.output_count() {
        for (all, own) in all.iter_mut().zip(events_of(&board, idx)) {
            *all |= own;
        }
    }
    // The last values stock wrote to `0xdc08` and `0xdc88` on a board with the same table. Its AUX word covers all
    // seven channels. This board uses 0 to 3 and 5; the pads of the HDMI and the DVI connector have one too.
    assert_eq!(all, [0x4000_4000, 0x0906_0906, 0x0070_7777]);
    assert_eq!(all[2] & !0x0777_7777, 0);
}

#[test]
fn an_event_is_told_once_to_every_output_of_its_connector() {
    let board = board();
    let mut io = Events::new();
    // As found on the card after power on, with a monitor on AUX channel 1 and GPIO line 17. Channel 5, that of the
    // DVI connector, recorded something too.
    io.recorded = [0x2d81_2d81, 0x0002_0002, 0x0333_00d0];
    assert_eq!(take_changed(&mut io, &board), 1 << 6 | 1 << 7 | 1 << 0);
    // Lines that carry no connector, unused channels and finished transactions stay as they are.
    assert_eq!(io.recorded, [0x2d81_2d81, 0, 0x0303_0080]);
    io.writes.clear();
    assert_eq!(take_changed(&mut io, &board), 0);
    assert!(io.writes.is_empty());
}

#[test]
fn each_kind_of_event_counts() {
    let board = board();
    let dvi = 1 << 0;
    let first_dp = 1 << 1 | 1 << 2;
    let hdmi = 1 << 5;
    for (recorded, changed) in [
        ([1 << 14, 0, 0], dvi),
        ([1 << 30, 0, 0], dvi),
        ([0, 1 << (27 - 16), 0], hdmi),
        ([0, 1 << 27, 0], hdmi),
        ([0, 0, 0x1 << 12], first_dp),
        ([0, 0, 0x2 << 12], first_dp),
        // A converter tells of the monitor behind it with an interrupt.
        ([0, 0, 0x4 << 12], first_dp),
        ([0, 0, 0x8 << 12], 0),
        ([1 << 30, 1 << 27, 0x2 << 12], dvi | hdmi | first_dp),
    ] {
        let mut io = Events::new();
        io.recorded = recorded;
        assert_eq!(take_changed(&mut io, &board), changed, "{recorded:x?}");
    }
}

#[test]
fn a_register_that_does_not_answer_changes_everything_and_clears_nothing() {
    for reg in RECORDS {
        let mut io = Events::new();
        io.recorded = [0x4000, 0x0002_0002, 0x10];
        io.dead = Some(reg);
        assert_eq!(take_changed(&mut io, &board()), u32::MAX);
        assert!(io.writes.is_empty());
    }
}

#[test]
fn an_output_without_a_line_and_a_channel_always_needs_a_look() {
    let mut board = board();
    for pin in &mut board.hpd_gpios {
        pin.valid = false;
    }
    let mut io = Events::new();
    assert_eq!(take_changed(&mut io, &board), 0);
    // The pad of the HDMI connector.
    board.i2c_ports[6] = None;
    assert_eq!(take_changed(&mut io, &board), 1 << 5);
    assert_eq!(take_changed(&mut io, &board), 1 << 5);
}

#[test]
fn a_low_line_is_a_plugged_connector() {
    let mut board = board();
    let mut io = Events::new();
    io.lines[17] = 0x1000;
    for idx in 0..board.outputs.output_count() {
        assert_eq!(plugged(&mut io, &board, idx), matches!(idx, 6 | 7), "{idx}");
    }
    io.dead = Some(GPIO_LINE_BASE + 4 * 17);
    assert!(!plugged(&mut io, &board, 6));
    // A line that is high while something is plugged in.
    for pin in &mut board.hpd_gpios {
        pin.active_low = false;
    }
    assert!(plugged(&mut io, &board, 0));
    io.lines[14] = 0x1000;
    assert!(!plugged(&mut io, &board, 0));
}
