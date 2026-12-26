//! The connect state of a Pascal card between two plug events (stock divergence SD-287).

use super::dp_tests::{port, topology, Port, SIBLING};
use super::gop_tests::DP_DPY;
use super::*;
use crate::gpu::gp10x_hotplug::tests::Events;
use nv_rs_abi::NvStatus;

/// The GPIO line of the connector with [`DP_DPY`] and [`SIBLING`].
const LINE: usize = 18;
/// AUX channel 2, a plug.
const AUX_PLUG: u32 = 0x1 << 8;
const BOTH: u32 = DP_DPY | SIBLING;

/// The DP port of that connector and the plug event registers.
struct Card {
    port: Port,
    events: Events,
}

impl RegisterIo for Card {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if Events::owns(offset) {
            self.events.read32(offset)
        } else {
            self.port.read32(offset)
        }
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if Events::owns(offset) {
            // An event has to be cleared before the look at the monitor, or one in between is lost.
            assert!(self.port.sink.writes.is_empty(), "cleared after a transfer");
            self.events.write32(offset, value)
        } else {
            self.port.write32(offset, value)
        }
    }
}

impl Card {
    fn with_monitor() -> Self {
        let mut card = Self {
            port: port(0x80, 0),
            events: Events::new(),
        };
        card.events.lines[LINE] = 0x1000;
        card
    }

    fn unplug(&mut self) {
        self.port.sink.hpd = false;
        self.port.sink.stat = 0;
        self.events.lines[LINE] = 0x5000;
        self.events.recorded[2] |= AUX_PLUG << 1;
    }

    /// The answer to a query, and whether it had to ask the port.
    fn query(&mut self, topo: &mut PreGspDisplayTopology, cached: bool) -> (u32, bool) {
        self.port.sink.writes.clear();
        let mut params = [0u8; 16];
        idx::put_u32(&mut params, 4, u32::from(cached));
        idx::put_u32(&mut params, 8, BOTH);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE,
                &mut params,
                Some(self),
                &mut |_| {},
            ),
            Some(NV_OK)
        );
        (idx::u32(&params, 8), !self.port.sink.writes.is_empty())
    }
}

#[test]
fn a_poll_asks_the_monitor_only_after_an_event() {
    let mut topo = topology();
    let mut card = Card::with_monitor();
    assert_eq!(card.query(&mut topo, true), (DP_DPY, true));
    for _ in 0..3 {
        assert_eq!(card.query(&mut topo, true), (DP_DPY, false));
    }
    card.unplug();
    // Something is unplugged and nothing has looked yet: the DDC lines of the sibling are read too.
    card.port.strict = false;
    assert_eq!(card.query(&mut topo, true).0, 0);
    assert_eq!(card.events.recorded, [0; 3]);
    assert_eq!(card.query(&mut topo, true), (0, false));
    let mut card = Card::with_monitor();
    assert_eq!(card.query(&mut topo, true), (0, false));
    card.events.recorded[1] = 1 << (LINE - 16);
    assert_eq!(card.query(&mut topo, true), (DP_DPY, true));
    assert!(topo.cached_edid(3).is_some());
}

#[test]
fn an_event_of_another_connector_leaves_this_one_alone() {
    let mut topo = topology();
    let mut card = Card::with_monitor();
    assert_eq!(card.query(&mut topo, true), (DP_DPY, true));
    card.events.recorded = [1 << 14, 1 << (27 - 16), 0x7 << 4];
    assert_eq!(card.query(&mut topo, true), (DP_DPY, false));
    assert_eq!(card.events.recorded, [0; 3]);
}

#[test]
fn a_full_query_always_asks() {
    let mut topo = topology();
    let mut card = Card::with_monitor();
    for _ in 0..2 {
        assert_eq!(card.query(&mut topo, false), (DP_DPY, true));
    }
    assert_eq!(card.query(&mut topo, true), (DP_DPY, false));
}

#[test]
fn a_silent_monitor_is_asked_until_it_answers() {
    let mut topo = topology();
    let mut card = Card::with_monitor();
    card.port.strict = false;
    let first = core::mem::replace(&mut card.port.sink.edid[0], 0x55);
    for _ in 0..3 {
        assert_eq!(card.query(&mut topo, true), (0, true));
    }
    card.port.sink.edid[0] = first;
    assert_eq!(card.query(&mut topo, true), (DP_DPY, true));
    assert_eq!(card.query(&mut topo, true), (DP_DPY, false));
    // A full query that finds nothing any more takes the state back.
    card.port.sink.edid[0] = 0x55;
    assert_eq!(card.query(&mut topo, false), (0, true));
    assert_eq!(card.query(&mut topo, true), (0, true));
}

#[test]
fn a_new_start_and_the_end_of_a_gop_output_ask_again() {
    let mut topo = topology();
    let mut card = Card::with_monitor();
    assert_eq!(card.query(&mut topo, true), (DP_DPY, true));
    let heads = topo.num_heads;
    topo.finalize_init(0x100, ArchFamily::Pascal, heads);
    assert_eq!(card.query(&mut topo, true), (DP_DPY, true));

    let mut topo = topology();
    topo.gop_dp_mask = DP_DPY;
    card.port.strict = false;
    assert_eq!(card.query(&mut topo, true).0, DP_DPY);
    assert_eq!(card.query(&mut topo, true), (DP_DPY, false));
    topo.retire_gop_dp_outputs(DP_DPY);
    assert_eq!(card.query(&mut topo, true), (DP_DPY, true));
}

#[test]
fn other_families_are_probed_and_their_event_registers_left_alone() {
    struct NoEvents(Port);
    impl RegisterIo for NoEvents {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            assert!(!Events::owns(offset), "read {offset:#x}");
            self.0.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            assert!(!Events::owns(offset), "write {offset:#x}");
            self.0.write32(offset, value)
        }
    }
    let mut topo = topology();
    topo.family = ArchFamily::Maxwell2;
    topo.connected_mask = SIBLING;
    let mut card = NoEvents(port(0x80, 0));
    card.0.strict = false;
    // The DDC lines do not answer, so a look finds nothing; the known state would say otherwise.
    assert_eq!(topo.connect_state(&mut card, &mut |_| {}, SIBLING, true), 0);
}
