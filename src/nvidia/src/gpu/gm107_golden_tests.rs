use super::*;
extern crate std;
use std::collections::BTreeMap;
use std::vec::Vec;

struct Regs(BTreeMap<u32, u32>);

impl Io for Regs {
    fn read32(&mut self, offset: u32) -> u32 {
        self.0.get(&offset).copied().unwrap_or(0)
    }
    fn write32(&mut self, offset: u32, _value: u32) {
        panic!("no write expected, got {offset:#x}");
    }
    fn delay_us(&mut self, _us: u32) {}
}

/// A Quadro M2000M: one GPC with five TPCs (BAR0 reads of the card).
fn m2000m() -> Regs {
    Regs(BTreeMap::from([(0x2_2430, 1), (0x50_2608, 0x0002_0005)]))
}

fn words(list: &[u32]) -> Vec<u8> {
    list.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// A netlist with the given regions, in `gr_netlist`'s layout.
fn netlist(regions: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = words(&[0, regions.len() as u32]);
    let (mut off, mut body) = (8 + regions.len() * 12, Vec::new());
    for (id, bytes) in regions {
        out.extend_from_slice(&words(&[*id, bytes.len() as u32, off as u32]));
        body.extend_from_slice(bytes);
        off += bytes.len();
    }
    out.extend_from_slice(&body);
    out
}

/// Regions 4, 5, 6 and 7 of a GM107 netlist; the method list names a Maxwell compute class.
fn gm107_netlist() -> Vec<u8> {
    netlist(&[
        (4, words(&[0x40_4000, 1])),
        (5, words(&[0x40_5800, 0, 2])),
        (6, words(&[0x40_8000, 3])),
        (7, words(&[0x0080_b1c0, 4])),
    ])
}

#[test]
fn regions_take_the_lists_and_the_active_units() {
    let raw = gm107_netlist();
    let regions = regions(&mut m2000m(), &raw).unwrap();
    assert_eq!((regions.gpc_count, regions.tpc_count), (1, 5));
    assert_eq!(regions.gpc_tpc_counts[..2], [5, 0]);
    assert_eq!(regions.sw_bundle_init, words(&[0x40_4000, 1]));
    assert_eq!(regions.sw_ctx_load, words(&[0x40_5800, 0, 2]));
    assert_eq!(regions.sw_method_init, words(&[0x0080_b1c0, 4]));
    assert!(regions.sw_veid_bundle_init.is_empty());
    assert!(super::super::gr_golden::validate_regions_gm107(&regions).is_ok());
}

#[test]
fn a_netlist_without_an_init_list_is_refused() {
    for missing in [4, 5, 7] {
        let raw = netlist(
            &[
                (4, words(&[0x40_4000, 1])),
                (5, words(&[0x40_5800, 0, 2])),
                (7, words(&[0x0080_b1c0, 4])),
            ]
            .into_iter()
            .filter(|(id, _)| *id != missing)
            .collect::<Vec<_>>(),
        );
        assert_eq!(regions(&mut m2000m(), &raw).err(), Some(INVALID_ARGUMENT));
    }
    assert_eq!(
        regions(&mut m2000m(), &[0; 4]).err(),
        Some(INVALID_ARGUMENT)
    );
}

#[test]
fn counts_that_are_not_a_gm10xs_are_refused() {
    let raw = gm107_netlist();
    for (gpcs, tpcs) in [
        (0, 5),
        (3, 5),
        (1, 0),
        (1, 6),
        (0xbadf_5040, 5),
        (1, 0xbadf_5040),
    ] {
        let mut regs = Regs(BTreeMap::from([(0x2_2430, gpcs), (0x50_2608, tpcs)]));
        assert!(regions(&mut regs, &raw).is_err(), "{gpcs:#x} {tpcs:#x}");
    }
}

#[test]
fn buffer_sizes_are_stocks_gm10x_sizes() {
    let sizes = BufferSizes::gm10x().unwrap();
    assert_eq!(
        (sizes.bundle, sizes.pagepool, sizes.attrib),
        (0x3000, 0x8000, 0x19_0000)
    );
    let cbs = sizes.at(0x1_0000_6000, 0x1_0020_0000, 0x1_0100_0000);
    assert_eq!(cbs.bundle_cb_size, 0x3000);
    // The exact size for five TPCs, as stock caches it before InitLocked.
    assert_eq!(cbs.attrib_cb_size, 0x18_f600);
    assert_eq!(cbs.pagepool_va, 0x1_0020_0000);
}

#[test]
fn buffer_sizes_do_not_follow_floorswept_tpcs() {
    // A GM107 with three of five TPCs still gets the chip-maximum attribute buffer.
    let raw = gm107_netlist();
    let mut regs = Regs(BTreeMap::from([(0x2_2430, 1), (0x50_2608, 3)]));
    let regions = regions(&mut regs, &raw).unwrap();
    assert_eq!(regions.tpc_count, 3);
    assert_eq!(BufferSizes::gm10x().unwrap().attrib, 0x19_0000);
}
