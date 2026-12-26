//! Pascal native DP outputs the kernel lights itself: advertised, probed over AUX, and kept
//! apart from the DDC probe of the TMDS sibling on the same connector.

use super::gop_tests::{zotac_1070_pascal_topology, DP_DPY};
use super::*;
use crate::gpu::gp10x_aux::tests::{AuxSink, PAD};
use nv_rs_abi::NvStatus;

const DP_IDX: usize = 3;
/// The TMDS output on the same connector and pad.
pub(super) const SIBLING: u32 = 1 << 4;
const PAD_PWR: u32 = HYBRID_PAD_BASE + PAD * HYBRID_PAD_STRIDE + 0xc;

/// An AUX sink on the DP output's port. Any register outside the AUX block and the pad fails
/// the test when `strict`: the TMDS sibling's DDC must not be touched.
pub(super) struct Port {
    pub(super) sink: AuxSink,
    pub(super) strict: bool,
}

impl RegisterIo for Port {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if !(0xd930..0xdd00).contains(&offset) {
            assert!(!self.strict, "read {offset:#x}");
            return Err(NvStatus(0xffff));
        }
        self.sink.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if !(0xd930..0xdd00).contains(&offset) {
            assert!(!self.strict, "write {offset:#x}");
            return Err(NvStatus(0xffff));
        }
        self.sink.write32(offset, value)
    }
}

fn seal(block: &mut [u8]) {
    let sum = block[..127].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    block[127] = sum.wrapping_neg();
}

/// A DP 1.1 sink with two HBR lanes, as a DP to VGA converter reports, in front of an analog
/// monitor (`input` = EDID byte 20) with `extensions` announced.
pub(super) fn port(input: u8, extensions: u8) -> Port {
    let mut sink = AuxSink::new();
    sink.dpcd[..16].fill(0);
    sink.dpcd[..8].copy_from_slice(&[0x11, 0x0a, 0x82, 0x41, 0x00, 0x03, 0x01, 0x81]);
    sink.edid = [0xff; 256];
    let block0 = &mut sink.edid[..128];
    block0.fill(0);
    block0[..8].copy_from_slice(&EDID_HEADER);
    block0[20] = input;
    block0[126] = extensions;
    seal(block0);
    Port { sink, strict: true }
}

pub(super) fn topology() -> PreGspDisplayTopology {
    let mut topo = zotac_1070_pascal_topology();
    topo.native_dp_mask = DP_DPY;
    assert!(topo.board.outputs.get(4).unwrap().is_tmds());
    assert_eq!(topo.board.aux_port_for_output(4), Some(PAD as u8));
    topo
}

fn probe(topo: &mut PreGspDisplayTopology, p: &mut Port, query: u32) -> u32 {
    topo.probe_connect_state(p, &mut |_| {}, query)
}

#[test]
fn a_native_dp_output_is_advertised_on_pascal_only() {
    let mut topo = topology();
    let tmds = topo.supported_display_mask() & !DP_DPY;
    assert_eq!(topo.supported_display_mask(), tmds | DP_DPY);
    // A bit that is not a DP output adds nothing.
    topo.native_dp_mask = DP_DPY | 1;
    assert_eq!(topo.supported_display_mask(), tmds | DP_DPY);
    topo.family = ArchFamily::Maxwell2;
    assert_eq!(topo.supported_display_mask(), tmds);
    topo.reset();
    assert_eq!(topo.native_dp_mask, 0);
}

#[test]
fn an_analog_monitor_behind_a_dp_converter_connects_and_its_sibling_is_not_probed() {
    let mut topo = topology();
    let mut p = port(0x08, 0);
    // The strict port fails the test on any DDC access for the sibling.
    assert_eq!(probe(&mut topo, &mut p, DP_DPY | SIBLING), DP_DPY);
    assert_eq!(topo.connected_mask & (DP_DPY | SIBLING), DP_DPY);
    assert_eq!(topo.cached_edid(DP_IDX).unwrap(), &p.sink.edid[..128]);
    // The pad was off and is off again.
    assert_eq!(p.read32(PAD_PWR), Ok(1));
    // The sibling alone: the DP sink found before still owns the pad.
    assert_eq!(probe(&mut topo, &mut p, SIBLING), 0);
    assert_eq!(topo.connected_mask & DP_DPY, DP_DPY);
    assert!(topo.cached_edid(DP_IDX).is_some());
    // Two HBR lanes carry 180 MHz at 24 bpp.
    assert!(topo.dp_mode_fits(DP_DPY, 108_000));
    assert!(topo.dp_mode_fits(DP_DPY, 162_000));
    assert!(!topo.dp_mode_fits(DP_DPY, 241_500));
    assert!(!topo.dp_mode_fits(SIBLING, 25_000));
}

#[test]
fn an_extension_block_is_kept_only_when_it_is_valid() {
    let mut topo = topology();
    let mut p = port(0x80, 1);
    assert_eq!(probe(&mut topo, &mut p, DP_DPY), DP_DPY);
    assert_eq!(topo.cached_edid(DP_IDX).unwrap().len(), 128);
    p.sink.edid[128..].fill(0x02);
    seal(&mut p.sink.edid[128..]);
    assert_eq!(probe(&mut topo, &mut p, DP_DPY), DP_DPY);
    assert_eq!(topo.cached_edid(DP_IDX).unwrap(), &p.sink.edid[..]);
}

#[test]
fn an_unplugged_or_silent_port_is_disconnected() {
    let mut topo = topology();
    let mut p = port(0x80, 0);
    assert_eq!(probe(&mut topo, &mut p, DP_DPY), DP_DPY);
    p.sink.hpd = false;
    p.sink.stat = 0;
    assert_eq!(probe(&mut topo, &mut p, DP_DPY), 0);
    assert_eq!(topo.connected_mask & DP_DPY, 0);
    assert!(topo.cached_edid(DP_IDX).is_none());
    assert!(!topo.dp_mode_fits(DP_DPY, 25_000));

    // Plugged, but no EDID (a passive DP to HDMI cable): the TMDS sibling gets its DDC probe.
    let mut p = port(0x80, 0);
    p.sink.edid[0] = 0x55;
    p.strict = false;
    assert_eq!(probe(&mut topo, &mut p, DP_DPY | SIBLING), 0);
    let mode = HYBRID_PAD_BASE + PAD * HYBRID_PAD_STRIDE;
    assert!(p.sink.writes.iter().any(|w| w.0 == mode));
}

#[test]
fn a_live_link_keeps_its_pad_and_survives_a_failed_read() {
    let mut topo = topology();
    let mut p = port(0x08, 0);
    assert_eq!(probe(&mut topo, &mut p, DP_DPY), DP_DPY);
    topo.set_head_active(1, DP_DPY, true);
    // The probe of a live output leaves the pad powered.
    assert_eq!(probe(&mut topo, &mut p, DP_DPY | SIBLING), DP_DPY);
    assert_eq!(p.read32(PAD_PWR), Ok(0));
    // It does not answer, but it is plugged: still connected, with its EDID.
    p.sink.edid[0] = 0x55;
    assert_eq!(probe(&mut topo, &mut p, DP_DPY | SIBLING), DP_DPY);
    assert!(topo.cached_edid(DP_IDX).is_some());
    assert!(topo.dp_mode_fits(DP_DPY, 108_000));
    // Unplugged: gone, and the live link still keeps the sibling's DDC away.
    p.sink.hpd = false;
    p.sink.stat = 0;
    assert_eq!(probe(&mut topo, &mut p, DP_DPY | SIBLING), 0);
}

#[test]
fn a_gop_lit_output_is_not_probed_even_when_the_kernel_could_light_it() {
    let mut topo = topology();
    topo.gop_dp_mask = DP_DPY;
    let mut p = port(0x80, 0);
    assert_eq!(probe(&mut topo, &mut p, DP_DPY), DP_DPY);
    assert!(p.sink.writes.is_empty());
    // Once its head is retired it is an ordinary output.
    topo.retire_gop_dp_outputs(DP_DPY);
    assert_ne!(topo.supported_display_mask() & DP_DPY, 0);
    assert_eq!(probe(&mut topo, &mut p, DP_DPY), DP_DPY);
    assert!(!p.sink.writes.is_empty());
}
